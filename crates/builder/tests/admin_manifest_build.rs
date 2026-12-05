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
///
/// 用 `EXAMKEY:PLAIN`（发布包 stub-template 的真实状态）：`EMBEDDED` 会被
/// S-P2-2 的「内嵌密钥模板默认拒绝」挡住（见 `check_stub_cli_exit_codes`）。
const STUB_BYTES: &[u8] = b"MZ EXAMKEY:PLAIN EES-CAPABILITY:capture-guard-v1 dummy stub";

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

// ---------------------------------------------------------------- #3：切屏次数取证

/// 用包内数据重算这名学生的试卷，造一张切屏次数为 `focus_lost` 的答题卡（密封后字节）。
///
/// 与单测里的 `make_sheet` 同一构造方式：答题卡的试卷指纹必须与本包一致，
/// 否则 `verify-answer-sheet` 会先死在绑定校验上，测不到文本输出。
fn sealed_sheet_with_focus_lost(pkg: &Path, k_manifest: &[u8; 32], focus_lost: u32) -> Vec<u8> {
    let bytes = std::fs::read(pkg).expect("读包");
    let payload = container::extract_payload(&bytes).expect("提取 payload");
    let (header, blob) = container::parse_header(payload, k_manifest).expect("解 header");
    let salt = hex::decode(&header.salt).expect("salt 应是 hex");
    let session = &header.sessions[0];
    let unlocked = container::try_unlock_session(session, &header, blob, 2021001, &salt)
        .expect("解锁信封")
        .expect("学号应在名单里");
    let data = container::decrypt_data(&unlocked.session_secret, &salt, &unlocked.data_ct)
        .expect("解密题库");
    let paper =
        common::picker::generate_paper(2021001, 1, &salt, &data.banks, |e, f| data.pick_for(e, f))
            .expect("重算试卷");
    let mut sheet =
        common::answer_sheet::AnswerSheet::from_paper(&paper, 2021001, 1, 1_700_000_000);
    sheet.set_answer(0, Some("B".into()), 1_700_000_100);
    sheet.focus_lost = focus_lost;
    sheet.freeze(1_700_000_200);
    common::answer_sheet::seal(k_manifest, &sheet).expect("密封答题卡")
}

/// 跑真实 `exam-builder verify-answer-sheet`（文本模式），返回进程输出。
fn run_verify_answer_sheet(file: &Path, pkg: &Path, master_file: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_exam-builder"))
        .args([
            "verify-answer-sheet",
            file.to_str().expect("路径应为 UTF-8"),
            "--package",
            pkg.to_str().expect("路径应为 UTF-8"),
            "--master-file",
            master_file.to_str().expect("路径应为 UTF-8"),
        ])
        .output()
        .expect("应能启动 exam-builder")
}

/// `verify-answer-sheet` 文本输出必须显示切屏次数（>0 时），0 时不显示。
///
/// 走真实 CLI（而不是只测格式化函数）：文本输出是教师实际看到的东西，
/// 参数解析 / 摘要拼装 / 退出码任一处漏掉都会在这里变红。
#[test]
fn verify_answer_sheet_shows_focus_lost_in_text_output() {
    let (pkg, k_manifest) = build_package("focus-lost", true);
    let dir = pkg.parent().expect("包路径应有父目录").to_path_buf();
    let master_file = dir.join("master.txt");
    // 与 `build_package` 使用的 master 相同（该用例只用 --master-file 传密钥）。
    std::fs::write(&master_file, "11".repeat(32)).expect("写密钥文件");

    // focus_lost=3：文本里必须能看到，且位置在「已答/未答」之后。
    let sheet_path = dir.join("answers-2021001-1-focus3.eea");
    std::fs::write(
        &sheet_path,
        sealed_sheet_with_focus_lost(&pkg, &k_manifest, 3),
    )
    .expect("写答题卡");
    let output = run_verify_answer_sheet(&sheet_path, &pkg, &master_file);
    assert!(
        output.status.success(),
        "带切屏次数的卡应当校验通过：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("切屏次数：3（考试期间离开窗口/页面）"),
        "文本输出必须显示切屏次数，实际：{text}"
    );

    // focus_lost=0（旧卡 / 没切过屏）：不显示该行，不打扰教师。
    let zero_path = dir.join("answers-2021001-1-focus0.eea");
    std::fs::write(
        &zero_path,
        sealed_sheet_with_focus_lost(&pkg, &k_manifest, 0),
    )
    .expect("写答题卡");
    let output = run_verify_answer_sheet(&zero_path, &pkg, &master_file);
    assert!(
        output.status.success(),
        "没切过屏的卡同样应校验通过：stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        !text.contains("切屏次数"),
        "focus_lost=0 时不应显示切屏行，实际：{text}"
    );
}

/// 跑真实 `exam-builder verify-answer-sheet --json`。
///
/// `clear_master_env` 用来构造「没给 --master-file 且环境变量也没有」的缺 master 场景。
fn run_verify_answer_sheet_json(
    file: &Path,
    pkg: &Path,
    master_file: Option<&Path>,
    clear_master_env: bool,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_exam-builder"));
    cmd.args([
        "verify-answer-sheet",
        file.to_str().expect("路径应为 UTF-8"),
        "--package",
        pkg.to_str().expect("路径应为 UTF-8"),
        "--json",
    ]);
    if let Some(master_file) = master_file {
        cmd.args([
            "--master-file",
            master_file.to_str().expect("路径应为 UTF-8"),
        ]);
    }
    if clear_master_env {
        cmd.env_remove("EXAM_MASTER");
    }
    cmd.output().expect("应能启动 exam-builder")
}

/// `--json` 输出：`sheet.focus_lost` 在 3 时必须存在、在 0 时必须省略，
/// 且 stdout 是**可解析的 JSON**（管理端脚本按 stdout 解析）。
#[test]
fn verify_answer_sheet_json_reports_focus_lost_and_omits_zero() {
    let (pkg, k_manifest) = build_package("focus-json", true);
    let dir = pkg.parent().expect("包路径应有父目录").to_path_buf();
    let master_file = dir.join("master.txt");
    std::fs::write(&master_file, "11".repeat(32)).expect("写密钥文件");

    for (focus_lost, expect_present) in [(3u32, true), (0u32, false)] {
        let sheet_path = dir.join(format!("answers-2021001-1-focus{focus_lost}.eea"));
        std::fs::write(
            &sheet_path,
            sealed_sheet_with_focus_lost(&pkg, &k_manifest, focus_lost),
        )
        .expect("写答题卡");
        let output = run_verify_answer_sheet_json(&sheet_path, &pkg, Some(&master_file), true);
        assert!(
            output.status.success(),
            "带切屏次数={focus_lost} 的卡应校验通过：stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value: serde_json::Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout 必须是合法 JSON：{e}，实际：{stdout}"));
        assert_eq!(value["ok"], serde_json::json!(true), "{value}");
        assert_eq!(value["binding"], serde_json::json!(true), "{value}");
        let sheet = value["sheet"].as_object().expect("sheet 应为对象");
        if expect_present {
            assert_eq!(
                sheet.get("focus_lost"),
                Some(&serde_json::json!(3)),
                "focus_lost=3 时 JSON 必须带该字段：{value}"
            );
        } else {
            assert!(
                !sheet.contains_key("focus_lost"),
                "focus_lost=0 时 JSON 必须省略该字段：{value}"
            );
        }
    }
}

/// 缺 master 的 `--json` 用法：退出码必须是 5，且 stdout 仍有 JSON
/// （不能是一条都没有的「静默失败」，管理端会把它当成解析错误）。
#[test]
fn verify_answer_sheet_json_missing_master_exits_5_with_json() {
    let (pkg, k_manifest) = build_package("json-no-master", true);
    let dir = pkg.parent().expect("包路径应有父目录").to_path_buf();
    let sheet_path = dir.join("answers-2021001-1-nomaster.eea");
    std::fs::write(
        &sheet_path,
        sealed_sheet_with_focus_lost(&pkg, &k_manifest, 0),
    )
    .expect("写答题卡");

    // 既不给 --master-file，也清掉 EXAM_MASTER：真正的「缺 master」。
    let output = run_verify_answer_sheet_json(&sheet_path, &pkg, None, true);
    assert_eq!(
        output.status.code(),
        Some(5),
        "缺 master 的退出码必须是 5：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("缺 master 时 stdout 仍必须是 JSON：{e}，实际：{stdout}"));
    assert_eq!(value["ok"], serde_json::json!(false), "{value}");
    assert_eq!(value["sheet"], serde_json::Value::Null, "{value}");
    assert!(
        value["message"]
            .as_str()
            .unwrap_or_default()
            .contains("主密钥"),
        "JSON message 必须说清缺 master：{value}"
    );
}

// ---------------------------------------------------------------- S-P2-2 / S-P2-3 门禁

/// 用真实 CLI 打包任意清单，返回进程输出（不 panic，便于断言失败路径）。
///
/// 目录里同时准备 `banks/m.json` 与 `banks/sub/m.json`，以及 `--banks` 之外的
/// `outside/outsidebank.json`（路径穿越用例的「外部可读文件」）。
fn run_build(case: &str, manifest_json: &str) -> std::process::Output {
    let dir = repo_root()
        .join("target")
        .join("s8-admin-manifest")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("banks").join("sub")).expect("创建测试目录");
    std::fs::write(dir.join("banks").join("m.json"), BANK_JSON).expect("写题库");
    std::fs::write(dir.join("banks").join("sub").join("m.json"), BANK_JSON).expect("写子目录题库");
    std::fs::create_dir_all(dir.join("outside")).expect("创建 --banks 之外的目录");
    std::fs::write(
        dir.join("outside").join("outsidebank.json"),
        r#"{"exam_id":"outsidebank","title":"外部题库","pick":1,"questions":[
             {"id":"q1","type":"single","stem":"外部","options":["a","b"],"answer":"A","score":1}]}"#,
    )
    .expect("写外部题库");
    std::fs::write(dir.join("manifest.json"), manifest_json).expect("写清单");
    std::fs::write(dir.join("stub.exe"), STUB_BYTES).expect("写 stub");
    let out = dir.join("StudentClient.exe");
    Command::new(env!("CARGO_BIN_EXE_exam-builder"))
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
            "--allow-weak-kdf",
        ])
        .env("EXAM_MASTER", "11".repeat(32))
        .output()
        .expect("应能启动 exam-builder")
}

/// 把管理端清单模板里的题库 `file` 换成指定值。
fn manifest_with_file(file: &str) -> String {
    admin_manifest_json(false).replace("\"file\": \"m.json\"", &format!("\"file\": {file:?}"))
}

/// S-P2-3：**动态负向测试**——清单 `file: "../outside/outsidebank.json"` 必须失败。
///
/// 旧实现 `banks_dir.join(file)` 直接读：这个用例会成功打包，并把 `--banks`
/// 之外的文件内容（含金丝雀）打进考试包（已在审阅里动态复现）。
#[test]
fn manifest_file_traversal_is_rejected() {
    let output = run_build(
        "traversal",
        &manifest_with_file("../outside/outsidebank.json"),
    );
    assert!(
        !output.status.success(),
        "清单 file 越出 --banks 时 build 必须失败：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("..") || stderr.contains("--banks"),
        "错误必须说明路径限制：{stderr}"
    );
    let dir = repo_root()
        .join("target")
        .join("s8-admin-manifest")
        .join("traversal");
    assert!(
        !dir.join("StudentClient.exe").exists(),
        "被拒绝时不能产出包"
    );
}

/// S-P2-3 控制组：正常相对子目录仍必须可以打包（避免修复把合法路径一起拒了）。
#[test]
fn manifest_file_relative_subdir_is_accepted() {
    let output = run_build("relative-subdir", &manifest_with_file("sub/m.json"));
    assert!(
        output.status.success(),
        "相对子目录的题库应可打包：stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// S-P2-2：`exam-builder check-stub` 是发布链可复用的闸门，退出码必须稳定。
#[test]
fn check_stub_cli_exit_codes() {
    let dir = repo_root().join("target").join("s8-check-stub");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试目录");
    let plain = dir.join("plain.exe");
    let embedded = dir.join("embedded.exe");
    let unknown = dir.join("unknown.exe");
    std::fs::write(&plain, STUB_BYTES).expect("写 plain stub");
    std::fs::write(&embedded, b"MZ EXAMKEY:EMBEDDED dummy stub").expect("写 embedded stub");
    std::fs::write(&unknown, b"MZ NOT_A_CLIENT").expect("写陌生 stub");

    let run = |stub: &Path| {
        Command::new(env!("CARGO_BIN_EXE_exam-builder"))
            .args([
                "check-stub",
                "--stub",
                stub.to_str().expect("路径应为 UTF-8"),
            ])
            .output()
            .expect("应能启动 exam-builder")
    };
    assert_eq!(run(&plain).status.code(), Some(0), "PLAIN 模板应通过");
    let embedded_out = run(&embedded);
    assert_eq!(
        embedded_out.status.code(),
        Some(2),
        "EMBEDDED 模板必须被拒绝：stdout={} stderr={}",
        String::from_utf8_lossy(&embedded_out.stdout),
        String::from_utf8_lossy(&embedded_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&embedded_out.stderr).contains("stub-template"),
        "拒绝信息必须提示模板要求"
    );
    assert_eq!(
        run(&unknown).status.code(),
        Some(3),
        "无法确认的模板返回 3，由脚本决定"
    );

    // 已打包的模板（含 P3-9 的「截断旧包」）也必须被 CLI 闸门拒绝。
    // 造一个结构自洽的最小 payload（MAGIC + 版本 + header 长度 + header 密文 + key_len=0 + 数据区）。
    let mut payload = Vec::new();
    payload.extend_from_slice(common::container::MAGIC);
    payload.extend_from_slice(&4u32.to_le_bytes());
    payload.extend_from_slice(&64u32.to_le_bytes());
    payload.extend_from_slice(&[0u8; 64]);
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(b"blob-area");
    let packed_bytes =
        common::container::append_payload_to_exe(STUB_BYTES, &payload).expect("构造已打包模板");
    let packed = dir.join("packed.exe");
    std::fs::write(&packed, &packed_bytes).expect("写已打包模板");
    assert_eq!(
        run(&packed).status.code(),
        Some(2),
        "已打包模板必须被拒绝（发布链不应把旧包当模板）"
    );
    let packed_truncated = dir.join("packed-truncated.exe");
    std::fs::write(&packed_truncated, &packed_bytes[..packed_bytes.len() - 16])
        .expect("写截断的已打包模板");
    assert_eq!(
        run(&packed_truncated).status.code(),
        Some(2),
        "末尾被截断 16 字节的旧包也必须被拒绝（P3-9）"
    );
}

/// P2：`check-stub --require-capture-guard` 的 CLI 契约（发布脚本按退出码判断）。
///
/// 默认行为必须保持兼容（旧 builder 的调用方不能红），加开关后缺能力标记一律 2。
#[test]
fn check_stub_require_capture_guard_cli() {
    let dir = repo_root().join("target").join("s8-check-stub-guard");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建测试目录");
    let current = dir.join("current.exe");
    let old_plain = dir.join("old-plain.exe");
    std::fs::write(&current, STUB_BYTES).expect("写当前 client 替身");
    std::fs::write(&old_plain, b"MZ EXAMKEY:PLAIN dummy old client").expect("写旧 client 替身");

    let run = |stub: &Path, require: bool, json: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_exam-builder"));
        cmd.args([
            "check-stub",
            "--stub",
            stub.to_str().expect("路径应为 UTF-8"),
        ]);
        if require {
            cmd.arg("--require-capture-guard");
        }
        if json {
            cmd.arg("--json");
        }
        cmd.output().expect("应能启动 exam-builder")
    };

    // 默认：旧行为，PLAIN 即可（脚本升级前后都能用）。
    assert_eq!(
        run(&old_plain, false, false).status.code(),
        Some(0),
        "默认不能收紧，否则旧调用方全红"
    );
    // 加开关：缺能力标记 → 拒绝（2），文案必须点出能力标记名。
    let out = run(&old_plain, true, false);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("EES-CAPABILITY:capture-guard-v1"),
        "拒绝文案必须点出缺的标记: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    // 带能力标记的当前 client：加开关仍通过。
    assert_eq!(run(&current, true, false).status.code(), Some(0));

    // --json：机器可读输出（发布脚本不必解析人类文案）。
    let out = run(&old_plain, true, true);
    assert_eq!(out.status.code(), Some(2));
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout 必须是合法 JSON：{e}，实际：{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(value["ok"], serde_json::json!(false));
    assert_eq!(value["exit_code"], serde_json::json!(2));
    assert_eq!(value["capability"], serde_json::json!(false));
    assert_eq!(value["require_capture_guard"], serde_json::json!(true));
}

/// 跑一次真实 CLI build，可指定 stub 字节与额外参数，返回 (输出, 测试目录)。
fn run_build_with(
    case: &str,
    manifest_json: &str,
    stub_bytes: &[u8],
    extra_args: &[&str],
) -> (std::process::Output, PathBuf) {
    let dir = repo_root()
        .join("target")
        .join("s8-admin-manifest")
        .join(case);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("banks")).expect("创建测试目录");
    std::fs::write(dir.join("banks").join("m.json"), BANK_JSON).expect("写题库");
    std::fs::write(dir.join("manifest.json"), manifest_json).expect("写清单");
    std::fs::write(dir.join("stub.exe"), stub_bytes).expect("写 stub");
    let out = dir.join("StudentClient.exe");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_exam-builder"));
    cmd.args([
        "build",
        "--manifest",
        dir.join("manifest.json").to_str().expect("路径应为 UTF-8"),
        "--banks",
        dir.join("banks").to_str().expect("路径应为 UTF-8"),
        "--stub",
        dir.join("stub.exe").to_str().expect("路径应为 UTF-8"),
        "--out",
        out.to_str().expect("路径应为 UTF-8"),
        "--allow-weak-kdf",
    ]);
    cmd.args(extra_args).env("EXAM_MASTER", "11".repeat(32));
    (cmd.output().expect("应能启动 exam-builder"), dir)
}

/// 造一个结构自洽的最小已打包文件（完整包形态）。
fn packed_stub_bytes() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(common::container::MAGIC);
    payload.extend_from_slice(&4u32.to_le_bytes());
    payload.extend_from_slice(&64u32.to_le_bytes());
    payload.extend_from_slice(&[0u8; 64]);
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.extend_from_slice(b"blob-area");
    common::container::append_payload_to_exe(STUB_BYTES, &payload).expect("构造已打包模板")
}

/// P3：把上一场成品当 `--stub` 时，必须在**生成信封之前**就拒绝。
///
/// 旧顺序先花几分钟生成几万个 Argon2 信封，最后 append 时才报错。断言 stdout 里
/// 没有「开始打包」——那是信封生成阶段的唯一入口提示，用户可见。
#[test]
fn packed_stub_is_rejected_before_envelope_generation() {
    let (output, dir) = run_build_with(
        "packed-early",
        &admin_manifest_json(true),
        &packed_stub_bytes(),
        &[],
    );
    assert!(!output.status.success(), "已打包 stub 必须导致 build 失败");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("已经是打包好的学生端"),
        "错误必须说明原因: stderr={stderr}"
    );
    assert!(
        !stdout.contains("开始打包"),
        "必须在生成信封之前拒绝（不能先跑完 Argon2）：stdout={stdout}"
    );
    assert!(!dir.join("StudentClient.exe").exists(), "不能产出半个包");
}

/// P3：`--allow-embedded-stub` 放行时必须打印「未校验密钥一致性」警告。
#[test]
fn embedded_stub_opt_in_prints_unverified_warning() {
    let embedded = b"MZ EXAMKEY:EMBEDDED EES-CAPABILITY:capture-guard-v1 dummy stub";
    // 不带开关：拒绝（CLI 参数接线）。
    let (output, _dir) = run_build_with(
        "embedded-rejected",
        &admin_manifest_json(true),
        embedded,
        &[],
    );
    assert!(!output.status.success(), "内嵌密钥模板默认必须拒绝");
    // 带开关：成功且输出警告。
    let (output, dir) = run_build_with(
        "embedded-allowed",
        &admin_manifest_json(true),
        embedded,
        &["--allow-embedded-stub"],
    );
    assert!(
        output.status.success(),
        "显式放行后应成功：stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("无法校验"),
        "放行时必须说明没有校验密钥一致性: stdout={stdout}"
    );
    assert!(dir.join("StudentClient.exe").is_file());
}

/// P2：`export-pins` 的 `--force` / 同路径保护在 CLI 层也要生效。
#[test]
fn export_pins_cli_force_semantics() {
    let dir = repo_root().join("target").join("s8-export-pins");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("banks")).expect("创建测试目录");
    std::fs::write(dir.join("banks").join("m.json"), BANK_JSON).expect("写题库");
    std::fs::write(
        dir.join("manifest.json"),
        admin_manifest_json(true).replace("\"pin_login\": true", ""),
    )
    .expect("写清单");
    std::fs::write(dir.join("stub.exe"), STUB_BYTES).expect("写 stub");
    let pkg = dir.join("pinpkg.exe");
    let pins = dir.join("pins.csv");
    let master = "11".repeat(32);
    let output = Command::new(env!("CARGO_BIN_EXE_exam-builder"))
        .args([
            "build",
            "--manifest",
            dir.join("manifest.json").to_str().expect("路径应为 UTF-8"),
            "--banks",
            dir.join("banks").to_str().expect("路径应为 UTF-8"),
            "--stub",
            dir.join("stub.exe").to_str().expect("路径应为 UTF-8"),
            "--out",
            pkg.to_str().expect("路径应为 UTF-8"),
            "--allow-weak-kdf",
            "--pin-login",
            "--emit-pins",
            pins.to_str().expect("路径应为 UTF-8"),
        ])
        .env("EXAM_MASTER", &master)
        .output()
        .expect("应能启动 exam-builder");
    assert!(
        output.status.success(),
        "构建 PIN 包应成功：stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let master_file = dir.join("master.txt");
    std::fs::write(&master_file, &master).expect("写密钥文件");

    let export = |out: &Path, force: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_exam-builder"));
        cmd.args([
            "export-pins",
            "--package",
            pkg.to_str().expect("路径应为 UTF-8"),
            "--out",
            out.to_str().expect("路径应为 UTF-8"),
            "--master-file",
            master_file.to_str().expect("路径应为 UTF-8"),
        ]);
        if force {
            cmd.arg("--force");
        }
        cmd.output().expect("应能启动 exam-builder")
    };

    // 新目标：不需要 --force。
    let fresh = dir.join("fresh.csv");
    assert!(export(&fresh, false).status.success(), "新目标应可导出");
    // 已存在 + 无 --force：拒绝，旧内容保留。
    let existing = dir.join("existing.csv");
    std::fs::write(&existing, "OLD").expect("写旧文件");
    let out = export(&existing, false);
    assert!(!out.status.success(), "已存在目标不带 --force 必须失败");
    assert_eq!(std::fs::read_to_string(&existing).unwrap(), "OLD");
    // 已存在 + --force：放行。
    assert!(
        export(&existing, true).status.success(),
        "带 --force 应可覆盖"
    );
    // --out == --package：拒绝，包内容不变。
    let before = std::fs::read(&pkg).unwrap();
    let out = export(&pkg, true);
    assert!(!out.status.success(), "输出与考试包同路径必须拒绝");
    assert_eq!(std::fs::read(&pkg).unwrap(), before, "考试包不能被覆盖");
}
