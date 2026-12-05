//! exam-server 的失败分支集成测试（第 3 项，P2）。
//!
//! 这些用例直接调 `route()`，不经过 TCP：既覆盖状态码与 JSON 字段，也不需要拉起
//! 真实端口；只有「端口占用」一条走 `bind_listener`。
//!
//! 为什么值得写：happy path 已经由 `scripts/smoke-web.sh` 端到端覆盖，但**失败分支**
//! 一直是空白——错误 PIN、限速、状态文件损坏、非法请求体这些路径恰恰是现场最容易
//! 出事的地方：状态文件坏掉时若返回 500，学生就再也进不去考场；写接口缺 CSRF 校验
//! 则任何网页都能替学生改答案。这里的每条断言都盯着「用户看得见的东西」：
//! 状态码、`error` 文案、磁盘上的 `.eea` / 状态文件 / 事件日志。
//!
//! 每个用例自带 fixture（独立目录 + `Drop` 清理），互不依赖执行顺序。

use std::path::Path;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use common::crypto::KdfParams;
use common::model::{ExamBank, Question, QuestionBody, Session, SessionExam};
use common::timegate;

use super::*;

const STUDENT: u64 = 2021001;
const SESSION_ID: u32 = 1;
const PIN: &str = "123456";
const BANK_FILE: &str = "demo";
const MASTER: [u8; 32] = [0x5a; 32];
const SALT: [u8; 16] = [0x11; 16];
/// 最小 Argon2 参数：真实参数（64 MiB / t=3）单次约 92 ms，几十次登录会让测试变得很慢，
/// 而这里要验证的是**限速与校验逻辑**，与 KDF 强度无关。
const KDF: KdfParams = KdfParams {
    m_cost: 8,
    t_cost: 1,
    p_cost: 1,
};

/// 全局串行锁。
///
/// `seal_hook` 是进程级观察点（main.rs 为了让「密封不在锁内」可确定性验证而提供），
/// 用例并行跑会互相串台；Windows 上临时目录与 ACL 操作也更容易互相踩。
/// 用例本身都很快，串行换确定性是划算的。
static SERIAL: Mutex<()> = Mutex::new(());

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

struct Fixture {
    app: Arc<App>,
    dir: PathBuf,
    banks: Vec<ExamBank>,
    pins: Option<container::PinMap>,
    /// 持有到用例结束：保证同一时刻只有一个用例在跑（见 `SERIAL`）。
    _serial: MutexGuard<'static, ()>,
}

impl Fixture {
    /// 3 道题（单选 / 填空 / 代码各一），无 PIN。
    fn new(tag: &str) -> Self {
        Self::with_questions(tag, 3, None)
    }

    /// 启用了每生 PIN 的包。
    fn with_pins(tag: &str) -> Self {
        Self::with_questions(tag, 3, Some(PIN.to_string()))
    }

    /// 额外带一道改错题（网页 fill/fix 格式校验的 HTTP 用例用）。
    fn with_fix_question(tag: &str) -> Self {
        let mut bank = demo_bank(3);
        bank.questions.push(Question {
            id: "q-fix".into(),
            qtype: "fix".into(),
            stem: "改错：把 x+x 改成 x*x".into(),
            options: Vec::new(),
            body: QuestionBody::Code {
                code: vec!["int f() {".into(), "  return x+x;".into(), "}".into()],
                blank_count: 1,
            },
            code_language: None,
            code_languages: Vec::new(),
            samples: Vec::new(),
            kp: None,
            difficulty: Some(1),
            answer: None,
            judge: None,
            score: 2,
        });
        Self::with_banks(tag, vec![bank], None)
    }

    fn with_questions(tag: &str, count: usize, pin: Option<String>) -> Self {
        Self::with_banks(tag, vec![demo_bank(count)], pin)
    }

    /// 带一道「代码很长、可改处很多」的改错题：用来测「输入 ≤1 MiB 但编码后超限」
    /// 与行数上限这类与题目规模相关的边界。
    fn with_long_fix_question(tag: &str) -> Self {
        let mut bank = demo_bank(3);
        bank.questions.push(Question {
            id: "q-fix-long".into(),
            qtype: "fix".into(),
            stem: "长改错".into(),
            options: Vec::new(),
            body: QuestionBody::Code {
                code: (1..=512).map(|line| format!("line {line}")).collect(),
                blank_count: 255,
            },
            code_language: None,
            code_languages: Vec::new(),
            samples: Vec::new(),
            kp: None,
            difficulty: Some(1),
            answer: None,
            judge: None,
            score: 2,
        });
        Self::with_banks(tag, vec![bank], None)
    }

    fn with_banks(tag: &str, banks: Vec<ExamBank>, pin: Option<String>) -> Self {
        let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let dir = test_dir(tag);
        let answers_dir = dir.join("answers");
        let state_dir = answers_dir.join("state");
        std::fs::create_dir_all(&state_dir).expect("创建测试目录失败");

        let pins = pin.map(|p| {
            let mut map = container::PinMap::new();
            map.insert((SESSION_ID, STUDENT), p);
            map
        });

        let now = unix_now();
        let payload = build_payload(&banks, &pins, now.saturating_sub(60), now + 3600);
        let k_manifest = container::manifest_key(&MASTER);
        let state_key = *crypto::hkdf_derive(&k_manifest, b"web-state", "web-state");
        let (header, _) = container::parse_header(&payload, &k_manifest).expect("解析测试 payload");
        let windows = session_windows_from(&header).expect("测试 payload 的场次时间必须带时区");

        let app = Arc::new(App {
            payload,
            k_manifest,
            answers_dir,
            state_dir,
            forced_session: None,
            state_key,
            clock: clock::Clock::system(),
            time_mode: clock::TimeMode::Off,
            conns: std::sync::atomic::AtomicUsize::new(0),
            rejected_conns: std::sync::atomic::AtomicUsize::new(0),
            gate: Gate::new(4),
            event_log: Mutex::new(()),
            receipt_log: Mutex::new(()),
            write_locks: Mutex::new(HashMap::new()),
            tmp_seq: std::sync::atomic::AtomicU64::new(0),
            tls_handshake_timeouts: std::sync::atomic::AtomicUsize::new(0),
            blocked_write: Mutex::new(()),
            // 真实默认是 60；这里收窄到 20，让「第 21 次 429」的用例短一点。
            login_rate_limit: 20,
            max_conns: 512,
            max_conns_per_ip: 64,
            conns_by_ip: std::sync::Mutex::new(HashMap::new()),
            persist_seqs: std::sync::Mutex::new(HashMap::new()),
            state: Mutex::new(State::default()),
            windows,
            finalize_retry: Mutex::new(HashMap::new()),
            // 默认按「仅教师可查看原卷」——与老师默认打包一致。
            review: common::model::StudentReviewPolicy::None,
            // 单元测试直接调 route()，不经过监听层，所以默认是明文模式。
            tls: None,
            secure_cookies: false,
            monitor_token: "a".repeat(64),
            monitor_write_mode: monitor::MonitorWriteMode::Allow,
            // 测试里默认关掉写冷却：不然同一个用例里连着两次写操作会互相 429。
            // 单独有一条用例把它调回 1 来验证限速本身。
            monitor_write_cooldown_secs: 0,
            monitor_last_write: Mutex::new(None),
            monitor_weak_token: false,
            roster: HashSet::new(),
            roster_known: false,
            roster_len: 0,
            pin_enabled: pins.is_some(),
        });

        Self {
            app,
            dir,
            banks,
            pins,
            _serial: serial,
        }
    }

    fn route(&self, req: &Request) -> Response {
        route(&self.app, req)
    }

    /// 模拟「进程重启」：内存状态清零、换一个全新的 `App`，但磁盘上的答题卡与状态
    /// 文件原样保留。用来验证「教师机崩溃 / 断电 / 误杀进程后重登能否拿回作答」。
    fn restart(&mut self) {
        let old = Arc::clone(&self.app);
        self.app = Arc::new(App {
            payload: old.payload.clone(),
            k_manifest: old.k_manifest,
            answers_dir: old.answers_dir.clone(),
            state_dir: old.state_dir.clone(),
            forced_session: old.forced_session,
            state_key: old.state_key,
            clock: clock::Clock::system(),
            time_mode: clock::TimeMode::Off,
            conns: std::sync::atomic::AtomicUsize::new(0),
            rejected_conns: std::sync::atomic::AtomicUsize::new(0),
            gate: Gate::new(4),
            event_log: Mutex::new(()),
            receipt_log: Mutex::new(()),
            write_locks: Mutex::new(HashMap::new()),
            tmp_seq: std::sync::atomic::AtomicU64::new(0),
            tls_handshake_timeouts: std::sync::atomic::AtomicUsize::new(0),
            blocked_write: Mutex::new(()),
            login_rate_limit: old.login_rate_limit,
            max_conns: 512,
            max_conns_per_ip: 64,
            conns_by_ip: std::sync::Mutex::new(HashMap::new()),
            persist_seqs: std::sync::Mutex::new(HashMap::new()),
            state: Mutex::new(State::default()),
            windows: old.windows.clone(),
            finalize_retry: Mutex::new(HashMap::new()),
            review: old.review,
            tls: old.tls.clone(),
            secure_cookies: old.secure_cookies,
            monitor_token: old.monitor_token.clone(),
            monitor_write_mode: old.monitor_write_mode,
            monitor_write_cooldown_secs: old.monitor_write_cooldown_secs,
            monitor_last_write: Mutex::new(None),
            monitor_weak_token: old.monitor_weak_token,
            roster: old.roster.clone(),
            roster_known: old.roster_known,
            roster_len: old.roster_len,
            pin_enabled: old.pin_enabled,
        });
    }

    fn login_from(&self, peer: IpAddr, student: u64, pin: Option<&str>) -> Response {
        let body = match pin {
            Some(p) => json!({"student_id": student, "pin": p}),
            None => json!({"student_id": student}),
        };
        self.route(&post_json("/api/login", body, peer).csrf())
    }

    fn login(&self, student: u64) -> Response {
        self.login_from(peer(1), student, None)
    }

    /// 登录并返回 token（断言 200）。
    fn login_ok(&self, student: u64) -> String {
        let resp = self.login(student);
        assert_status(&resp, 200, "名单内学号应登录成功");
        token_from_cookie(&resp)
    }

    /// 带 PIN 登录并返回 token（断言 200）。
    fn login_ok_pin(&self, student: u64, pin: Option<&str>) -> String {
        let resp = self.login_from(peer(1), student, pin);
        assert_status(&resp, 200, "正确 PIN 应登录成功");
        token_from_cookie(&resp)
    }

    fn paper_json(&self, token: &str) -> Value {
        let resp = self.route(&get_csrf("/api/paper", peer(1)).token(token));
        assert_status(&resp, 200, "取卷应成功");
        json_body(&resp)
    }

    fn qids(&self, token: &str) -> Vec<String> {
        self.paper_json(token)["paper"]["sections"][0]["items"]
            .as_array()
            .unwrap_or_else(|| panic!("试卷里应有 sections[0].items"))
            .iter()
            .map(|item| {
                item["id"]
                    .as_str()
                    .unwrap_or_else(|| panic!("题目缺少 id：{item}"))
                    .to_string()
            })
            .collect()
    }

    fn save(&self, token: &str, qid: &str, value: &str) -> Response {
        self.route(
            &put_json("/api/answer", json!({"qid": qid, "value": value}), peer(1))
                .csrf()
                .token(token),
        )
    }

    fn submit(&self, token: &str) -> Response {
        self.route(
            &post_json("/api/submit", json!({}), peer(1))
                .csrf()
                .token(token),
        )
    }

    /// 直接往内存里的作答表塞一题（不走 HTTP）。
    ///
    /// 只给「整卡超限」这类**需要先有 16 MiB 卡片**的用例用：走 HTTP 逐题填满会写 16 次
    /// 状态文件（合计 136 MB），在 Windows 上被杀毒扫描拖到 27 秒；这里只造内存态，
    /// 真正被测的 413 判定与回滚仍走一次真实请求。
    fn seed_answer(&self, token: &str, qid: &str, value: &str) {
        let mut state = self.app.state.lock().unwrap();
        let st = state.students.get_mut(token).expect("token 应有效");
        Arc::make_mut(&mut st.answers).insert(qid.to_string(), value.to_string());
    }

    /// 往状态表里直接插一个学生（只给「批量收卷部分失败」这类需要在场多人的用例用）。
    ///
    /// 为什么不再登录一次：同学号是单会话（重新登录会顶掉旧 token），造不出
    /// 「两个人同时在线」的场面；这里借用已有学生的卷面，复制出第二个学号。
    fn insert_fake_student(&self, token: &str, student_id: u64) {
        let now = self.app.now();
        let mut state = self.app.lock_state();
        let (paper, session_id) = {
            let source = state
                .students
                .values()
                .next()
                .expect("先登录一个学生，借用他的卷面");
            (source.paper.clone(), source.session_id)
        };
        state.students.insert(
            token.to_string(),
            Student {
                student_id,
                session_id,
                paper,
                answers: Arc::new(BTreeMap::new()),
                submitted: false,
                exported: None,
                sealed: false,
                last_seen: now,
                logged_in_at: now,
                submitted_at: 0,
                switches: 0,
                last_switch_at: 0,
            },
        );
        state
            .tokens_by_student
            .insert(student_id, token.to_string());
    }

    fn state_path(&self) -> PathBuf {
        self.app
            .state_dir
            .join(format!("{STUDENT}-{SESSION_ID}.json"))
    }

    fn eea_files(&self) -> Vec<PathBuf> {
        files_with_ext(&self.app.answers_dir, "eea")
    }

    /// 设置名单（`--roster` 的等价物）。
    fn set_roster(&mut self, ids: &[u64]) {
        let app = Arc::get_mut(&mut self.app).expect("换名单时不应有其它 Arc 持有者");
        app.roster = ids.iter().copied().collect();
        app.roster_len = ids.len();
        app.roster_known = true;
    }

    /// 切换监考写操作开关。
    fn set_monitor_write_mode(&mut self, mode: monitor::MonitorWriteMode) {
        let app = Arc::get_mut(&mut self.app).expect("换写模式时不应有其它 Arc 持有者");
        app.monitor_write_mode = mode;
    }

    /// 带监考令牌的 GET。
    fn monitor_get(&self, path: &str) -> Response {
        let mut req = get(path, peer(1));
        req.headers
            .insert("x-monitor-token".into(), self.app.monitor_token.clone());
        self.route(&req)
    }

    /// 带监考令牌 + CSRF 的 POST。
    fn monitor_post(&self, path: &str, body: Value) -> Response {
        let mut req = post_json(path, body, peer(1)).csrf();
        req.headers
            .insert("x-monitor-token".into(), self.app.monitor_token.clone());
        self.route(&req)
    }

    /// 带学生会话的网页事件上报（`POST /api/monitor/event`）。
    fn web_event(&self, token: &str, kind: &str) -> Response {
        self.route(
            &post_json("/api/monitor/event", json!({"kind": kind}), peer(1))
                .csrf()
                .token(token),
        )
    }

    /// 把切屏节流时间戳清零，模拟「过了一秒再切一次」（服务端有 1 秒节流）。
    fn pass_switch_throttle(&self, token: &str) {
        let mut state = self.app.state.lock().unwrap();
        let st = state.students.get_mut(token).expect("会话应有效");
        st.last_switch_at = 0;
    }

    /// 读 `/api/time` 里的切屏累计值。
    fn switches_of(&self, token: &str) -> u64 {
        let resp = self.route(&get_csrf("/api/time", peer(1)).token(token));
        assert_status(&resp, 200, "取时应成功");
        json_body(&resp)["switches"]
            .as_u64()
            .unwrap_or_else(|| panic!("/api/time 应报告 switches：{:?}", resp.body))
    }

    fn monitor_stats(&self) -> Value {
        let resp = self.monitor_get("/api/monitor/stats");
        assert_status(&resp, 200, "带令牌取监考统计应成功");
        json_body(&resp)
    }

    fn events(&self) -> Vec<Value> {
        let path = self.app.answers_dir.join("events.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("事件日志每行都应是 JSON"))
            .collect()
    }

    /// 给 fixture 装上 TLS 配置（`handle()` 会据此握手）；同时打开 Secure cookie。
    fn set_tls(&mut self, config: Arc<rustls::ServerConfig>) {
        let app = Arc::get_mut(&mut self.app).expect("装 TLS 时不应有其它 Arc 持有者");
        app.tls = Some(config);
        app.secure_cookies = true;
    }

    /// 切换「cookie 是否带 Secure」（TLS 模式为 true）。
    fn set_secure_cookies(&mut self, secure: bool) {
        let app = Arc::get_mut(&mut self.app).expect("换 cookie 策略时不应有其它 Arc 持有者");
        app.secure_cookies = secure;
    }

    /// 改包里的回看策略（网页端要按它决定交卷后还下不下发卷面）。
    fn set_review(&mut self, policy: common::model::StudentReviewPolicy) {
        let app = Arc::get_mut(&mut self.app).expect("换策略时不应有其它 Arc 持有者");
        app.review = policy;
    }

    /// 把场次窗口设成任意区间（重打包 payload + **同步刷新窗口缓存**）。
    fn set_window(&mut self, start: u64, end: u64) {
        let payload = build_payload(&self.banks, &self.pins, start, end);
        let app = Arc::get_mut(&mut self.app).expect("换 payload 时不应有其它 Arc 持有者");
        app.payload = payload;
        let (header, _) = container::parse_header(&app.payload, &app.k_manifest)
            .expect("解析新 payload 的 header");
        app.windows = session_windows_from(&header).expect("测试 payload 的场次时间必须带时区");
    }

    /// 换成「两个不重叠场次」的包，并设定当前时钟与强制登录场次。
    ///
    /// 场次 1 = [now - 1h, now + 1h)，场次 2 = [now + 1h, now + 2h)，两窗不重叠。
    /// `offset_secs` 推进「现在」：0 → 场次 1 开着；3605 → 越过边界进入场次 2。
    /// 用来验证「同一学生多场次不串数据」——只改 payload/windows/clock 不够，
    /// 窗口是启动时缓存的，必须一起刷新（见 `set_window` 的注释）。
    fn setup_two_sessions(&mut self, forced: u32, offset_secs: i64) {
        let now = unix_now();
        let exam = SessionExam {
            file: BANK_FILE.into(),
            pick: None,
            difficulty_min: None,
            difficulty_max: None,
        };
        let sessions = vec![
            Session {
                session_id: 1,
                start: rfc3339(now.saturating_sub(3600)),
                end: rfc3339(now + 3600),
                students: vec![STUDENT],
                exams: vec![exam.clone()],
                sections: Vec::new(),
            },
            Session {
                session_id: 2,
                start: rfc3339(now + 3600),
                end: rfc3339(now + 7200),
                students: vec![STUDENT],
                exams: vec![exam],
                sections: Vec::new(),
            },
        ];
        let payload = container::build_payload_with_pins(
            &MASTER,
            &self.banks,
            &sessions,
            &SALT,
            KDF,
            false,
            self.pins.as_ref(),
        )
        .expect("构造双场次 payload 失败");
        let app = Arc::get_mut(&mut self.app).expect("换 payload 时不应有其它 Arc 持有者");
        app.payload = payload;
        let (header, _) = container::parse_header(&app.payload, &app.k_manifest)
            .expect("解析新 payload 的 header");
        app.windows = session_windows_from(&header).expect("测试 payload 的场次时间必须带时区");
        app.forced_session = Some(forced);
        app.clock = clock::Clock::with_offset_secs(offset_secs);
    }

    /// 把场次窗口改成「已经结束」，模拟时间走过收卷时刻。
    ///
    /// 为什么不 `sleep`：场次时间是**整秒**，`end = 现在 + 1` 再 `sleep(1.2s)` 能否跨过
    /// 边界取决于构造 fixture 时的小数部分（实测会在 0–0.8 秒之间抖），这种用例迟早
    /// 变成 CI 里的偶发红灯。直接换一份 `end` 已过去的 payload 是确定性的，也快。
    ///
    /// 只替换 `App::payload` + `App::windows`：已登录学生的内存试卷不受影响，
    /// 但窗口自 v1.4.9 起是**启动时缓存**的，不同步刷新缓存「过期」不会生效。
    fn expire_session(&mut self) {
        let now = unix_now();
        let payload = build_payload(
            &self.banks,
            &self.pins,
            now.saturating_sub(3600),
            now.saturating_sub(5),
        );
        let app = Arc::get_mut(&mut self.app).expect("换 payload 时不应有其它 Arc 持有者");
        app.payload = payload;
        let (header, _) = container::parse_header(&app.payload, &app.k_manifest)
            .expect("解析新 payload 的 header");
        app.windows = session_windows_from(&header).expect("测试 payload 的场次时间必须带时区");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// 卸掉全局观察器的 RAII 包装：用例 panic 时也要清掉 `seal_hook`，
/// 否则后续用例会一直触发这个闭包（它持有 `Arc<App>`，还会让 `Arc::get_mut` 失效）。
struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        seal_hook::set(None);
    }
}

// ---------------------------------------------------------------------------
// 构造工具
// ---------------------------------------------------------------------------

fn test_dir(tag: &str) -> PathBuf {
    // AGENTS.md：测试禁止用 `std::env::temp_dir()`（MSYS 下原生进程写不进 /tmp）。
    // 统一放仓库 `target/` 下；目录名带进程 id，避免残留目录与并行用例互撞。
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("定位仓库根目录失败");
    let dir = root
        .join("target")
        .join("server-tests")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Unix 秒 → RFC3339（显式 `+08:00`）。
///
/// 复用 `timegate` 的日历换算，避免测试里再手写一遍日期算法；时区**必须**显式带偏移
/// ——仓库不变量：无偏移时间会被当成 UTC，静默偏 8 小时。
fn rfc3339(unix: u64) -> String {
    let local = timegate::format_unix_at_offset(unix, 8 * 3600);
    format!("{}+08:00", local.replacen(' ', "T", 1))
}

fn session(start: u64, end: u64) -> Session {
    Session {
        session_id: SESSION_ID,
        start: rfc3339(start),
        end: rfc3339(end),
        students: vec![STUDENT],
        exams: vec![SessionExam {
            file: BANK_FILE.into(),
            pick: None,
            difficulty_min: None,
            difficulty_max: None,
        }],
        sections: Vec::new(),
    }
}

fn build_payload(
    banks: &[ExamBank],
    pins: &Option<container::PinMap>,
    start: u64,
    end: u64,
) -> Vec<u8> {
    let sessions = vec![session(start, end)];
    container::build_payload_with_pins(&MASTER, banks, &sessions, &SALT, KDF, false, pins.as_ref())
        .expect("构造 payload 失败（fixture 参数不合法）")
}

/// 测试题库：前两题固定为「单选 + 填空」，其余补单选（用于整卡容量上限那条用例）。
fn demo_bank(count: usize) -> ExamBank {
    let mut questions = Vec::with_capacity(count.max(3));
    for index in 0..count.max(3) {
        let (id, qtype, options) = match index {
            0 => (
                "q-single".to_string(),
                "single",
                vec!["1".into(), "2".into(), "3".into(), "4".into()],
            ),
            1 => ("q-fill".to_string(), "fill", Vec::new()),
            _ => (
                format!("q{index:02}"),
                "single",
                vec!["1".into(), "2".into(), "3".into(), "4".into()],
            ),
        };
        questions.push(Question {
            id: id.clone(),
            qtype: qtype.into(),
            stem: format!("第 {index} 题：1+1=?"),
            options,
            // 填空给一个真实的 `blank_count`：网页端按空补行/校验行数的逻辑依赖它。
            body: match index {
                1 => QuestionBody::Template {
                    template: "____①____ ____②____".into(),
                    blank_count: 2,
                },
                _ => QuestionBody::Text,
            },
            code_language: None,
            code_languages: Vec::new(),
            samples: Vec::new(),
            kp: None,
            difficulty: Some(1),
            answer: None,
            judge: None,
            score: 2,
        });
    }
    ExamBank {
        exam_id: BANK_FILE.into(),
        title: "测试题库".into(),
        pick: questions.len() as u32,
        questions,
    }
}

// ---------------------------------------------------------------------------
// 请求 / 响应工具
// ---------------------------------------------------------------------------

fn peer(index: u8) -> IpAddr {
    IpAddr::V4(std::net::Ipv4Addr::new(127, 0, 0, index))
}

/// 取响应体 JSON（`Response` 只存字节，测试里统一从字节解析）。
fn body_json(resp: &Response) -> Value {
    serde_json::from_slice(&resp.body).unwrap_or_else(|e| {
        panic!(
            "响应不是 JSON：{e}，body={}",
            String::from_utf8_lossy(&resp.body)
        )
    })
}

fn request(method: &str, path: &str, peer: IpAddr, body: Vec<u8>) -> Request {
    Request {
        method: method.into(),
        path: path.into(),
        headers: HashMap::new(),
        body,
        peer,
    }
}

fn get(path: &str, peer: IpAddr) -> Request {
    request("GET", path, peer, Vec::new())
}

/// 带 `X-EES-CSRF: 1` 的 GET。
///
/// `/api/paper`、`/api/time` 自 v1.11.1 起也要求 CSRF 头：否则学生把地址栏
/// 直接指向 `/api/paper` 就能拿到全卷 JSON，绕过网页端防复制。只读接口的业务
/// 测试都应该用这个 helper，而不是裸 `get`。
fn get_csrf(path: &str, peer: IpAddr) -> Request {
    get(path, peer).csrf()
}

fn post_json(path: &str, body: Value, peer: IpAddr) -> Request {
    request("POST", path, peer, body.to_string().into_bytes())
}

fn put_json(path: &str, body: Value, peer: IpAddr) -> Request {
    request("PUT", path, peer, body.to_string().into_bytes())
}

impl Request {
    fn csrf(mut self) -> Self {
        self.headers.insert("x-ees-csrf".into(), "1".into());
        self
    }
    fn token(mut self, token: &str) -> Self {
        self.headers
            .insert("cookie".into(), format!("ees_token={token}"));
        self
    }
}

fn json_body(resp: &Response) -> Value {
    serde_json::from_slice(&resp.body).unwrap_or_else(|e| {
        panic!(
            "响应不是合法 JSON（{e}）：status={} body={:?}",
            resp.status,
            String::from_utf8_lossy(&resp.body)
        )
    })
}

fn err_msg(resp: &Response) -> String {
    json_body(resp)
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn assert_status(resp: &Response, want: u16, what: &str) {
    assert_eq!(
        resp.status,
        want,
        "{what}：期望 {want}，实际 {} —— body={:?}",
        resp.status,
        String::from_utf8_lossy(&resp.body)
    );
}

fn token_from_cookie(resp: &Response) -> String {
    let raw = resp
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie"))
        .unwrap_or_else(|| panic!("登录成功必须下发 Set-Cookie；headers={:?}", resp.headers))
        .1
        .clone();
    raw.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .strip_prefix("ees_token=")
        .unwrap_or_else(|| panic!("Set-Cookie 里没有 ees_token：{raw}"))
        .to_string()
}

fn files_with_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some(ext))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

fn file_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 1. 登录：PIN 与身份错误
// ---------------------------------------------------------------------------

/// 启用 PIN 后，错误 PIN 与漏填 PIN 都必须被拒绝。
///
/// 为什么重要：PIN 是「同班同学互相替考」的唯一屏障；如果错误 PIN 也能拿到信封，
/// 这个开关就形同虚设，而界面上看不出任何异常。
#[test]
fn wrong_and_missing_pin_are_rejected() {
    let f = Fixture::with_pins("pin");

    let ok = f.login_from(peer(1), STUDENT, Some(PIN));
    assert_status(&ok, 200, "正确 PIN 应登录成功");
    assert_eq!(json_body(&ok)["ok"], json!(true));
    assert!(!token_from_cookie(&ok).is_empty(), "登录成功必须下发 token");

    let wrong = f.login_from(peer(1), STUDENT, Some("000000"));
    assert_status(&wrong, 401, "错误 PIN 必须被拒绝");
    assert!(
        err_msg(&wrong).contains("学号或 PIN"),
        "提示应说明是学号/PIN 不对，而不是暴露「这个学号存在」：{}",
        err_msg(&wrong)
    );

    let missing = f.login_from(peer(1), STUDENT, None);
    assert_status(&missing, 401, "启用 PIN 后缺 pin 字段必须被拒绝");
    assert!(
        err_msg(&missing).contains("学号或 PIN"),
        "实际：{}",
        err_msg(&missing)
    );
}

/// 名单外学号 401；缺 `student_id` / 请求体不是 JSON 则是 400（客户端 bug，不是身份失败）。
///
/// 为什么区分 400 与 401：把客户端格式错误报成「学号或 PIN 不正确」会让学生反复试 PIN，
/// 现场排障时也看不出真正原因。
#[test]
fn unknown_student_and_malformed_bodies_are_rejected() {
    let f = Fixture::new("bad-login");

    let stranger = f.login_from(peer(1), 9_999_999, None);
    assert_status(&stranger, 401, "名单外学号必须被拒绝");
    assert!(
        err_msg(&stranger).contains("学号或 PIN"),
        "实际：{}",
        err_msg(&stranger)
    );

    let no_id = f.route(&post_json("/api/login", json!({"pin": "1"}), peer(1)).csrf());
    assert_status(&no_id, 400, "缺 student_id 应是 400");
    assert!(
        err_msg(&no_id).contains("缺少 student_id"),
        "实际：{}",
        err_msg(&no_id)
    );

    let not_json = f.route(&request("POST", "/api/login", peer(1), b"{not json".to_vec()).csrf());
    assert_status(&not_json, 400, "请求体不是 JSON 应是 400");
    assert!(
        err_msg(&not_json).contains("不是合法 JSON"),
        "实际：{}",
        err_msg(&not_json)
    );
}

// ---------------------------------------------------------------------------
// 2. 登录限速（按 IP / 按学号 / 窗口过期）
// ---------------------------------------------------------------------------

/// 同一 IP 第 21 次登录必须 429，且换一个 IP 立刻可用。
///
/// 为什么重要：限速是挡「一台机器穷举学号」的唯一手段；而如果限速是全局的，
/// 机房里一个人试错就会连坐全班——所以要同时断言「按 IP 计」。
#[test]
fn ip_login_limit_blocks_the_21st_attempt() {
    let f = Fixture::new("ip-limit");

    // 用名单外学号：同一学号 10 次就会先撞到学号维度的限速，掩盖这条 IP 断言。
    for i in 0..20u64 {
        let resp = f.login_from(peer(9), 9_000_000 + i, None);
        assert_status(&resp, 401, "前 20 次应放行到身份校验");
    }
    let blocked = f.login_from(peer(9), 9_000_099, None);
    assert_status(&blocked, 429, "同一 IP 第 21 次必须被限速");
    assert!(
        err_msg(&blocked).contains("一分钟"),
        "提示要告诉用户等多久：{}",
        err_msg(&blocked)
    );

    let other = f.login_from(peer(8), STUDENT, None);
    assert_status(&other, 200, "另一个 IP 不应受影响");
}

/// 格式错误的请求不应消耗「按 IP」的登录配额。
///
/// 为什么重要：同一 NAT 后面全班共用一个 IP 桶。旧客户端、浏览器插件、扫描器
/// 发几个坏请求就把名额占满，真实学生会被 429 挡在门外一分钟——现场表现为
/// 「全班突然都登不上，过一会儿又好了」，极难排查。
#[test]
fn malformed_requests_do_not_consume_login_quota() {
    let f = Fixture::new("bad-json-quota");
    let limit = f.app.login_rate_limit as usize;

    for _ in 0..limit + 5 {
        let bad = f.route(&request("POST", "/api/login", peer(3), b"not json".to_vec()).csrf());
        assert_status(&bad, 400, "非法 JSON 应 400");
    }
    // 合法 JSON 但缺学号：同样不是一次「登录尝试」。
    for _ in 0..limit + 5 {
        let missing = f.route(&post_json("/api/login", json!({"pin": "1"}), peer(3)).csrf());
        assert_status(&missing, 400, "缺学号应 400");
    }

    assert_status(
        &f.login_from(peer(3), STUDENT, None),
        200,
        "坏请求不得占用登录配额",
    );
}

/// 同一学号（不同 IP）第 11 次必须 429。
///
/// 为什么重要：只按 IP 限速挡不住「换 IP 继续试同一个学号的 PIN」。
#[test]
fn student_login_limit_blocks_the_11th_attempt() {
    let f = Fixture::new("student-limit");

    for i in 0..10u8 {
        let resp = f.login_from(peer(20 + i), 8_888_888, None);
        assert_status(&resp, 401, "前 10 次应放行到身份校验（名单外 → 401）");
    }
    let blocked = f.login_from(peer(30), 8_888_888, None);
    assert_status(&blocked, 429, "同一学号第 11 次必须被限速");
    assert!(
        err_msg(&blocked).contains("该学号"),
        "实际：{}",
        err_msg(&blocked)
    );
}

/// 限速窗口过期后必须重新放行。
///
/// 为什么重要：限速写成「永久拉黑」的话，课上一次误操作就会让学生整场进不来。
/// 这里改内存里的时间戳（等价于一分钟过去），而不是 sleep 60 秒。
#[test]
fn ip_limit_window_resets_after_a_minute() {
    let f = Fixture::new("limit-reset");

    for i in 0..20u64 {
        assert_status(
            &f.login_from(peer(9), 9_100_000 + i, None),
            401,
            "填满一分钟窗口",
        );
    }
    assert_status(
        &f.login_from(peer(9), 9_100_099, None),
        429,
        "第 21 次应先被限速",
    );

    {
        let mut state = f.app.state.lock().unwrap();
        state
            .attempts
            .insert(peer(9), (20, unix_now().saturating_sub(120)));
    }

    let after = f.login_from(peer(9), STUDENT, None);
    assert_status(&after, 200, "窗口过期后应重新放行");
    assert_eq!(
        f.app.state.lock().unwrap().attempts[&peer(9)].0,
        1,
        "窗口过期后计数应重置、再从 1 开始"
    );
}

// ---------------------------------------------------------------------------
// 3. 状态文件：损坏 / 换密钥 / 密文
// ---------------------------------------------------------------------------

/// 状态文件损坏时仍能登录，且表现为「没有状态」而不是 500。
///
/// 为什么重要：断电、磁盘满、半截写入都会让状态文件解不开。如果这时登录直接 500，
/// 学生就被永久挡在考场外；正确行为是丢掉坏状态、让人重新作答（答题卡另外还有）。
#[test]
fn corrupted_state_file_still_lets_the_student_in() {
    let f = Fixture::new("corrupt-state");

    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    let path = f.state_path();
    assert!(path.is_file(), "交卷后应写出状态文件：{}", path.display());
    std::fs::write(&path, b"\x00\x01broken-state-file\xff").expect("写坏状态文件失败");

    let again = f.login_ok(STUDENT);
    let paper = f.paper_json(&again);
    assert_eq!(
        paper["submitted"],
        json!(false),
        "状态文件坏了应视为「没有状态」，不能把学生挡在门外"
    );
    assert_eq!(paper["answers"], json!({}), "损坏的状态不应带出半截答案");
}

/// 用别的密钥加密的「状态文件」必须读不出来（诚实客户端假设：磁盘上的东西不可信）。
///
/// 为什么重要：状态文件可被同机其他账户替换（ACL 是第二道防线，不是唯一防线）。
/// 若实现「解不开也照用」，攻击者就能伪造 `submitted: true` 或塞入假答案。
#[test]
fn foreign_key_state_file_is_ignored() {
    let f = Fixture::new("foreign-key");
    let path = f.state_path();
    std::fs::create_dir_all(path.parent().expect("状态文件应在目录里")).expect("建目录失败");

    let other_key = [0x42u8; 32];
    let plain = json!({
        "student_id": STUDENT,
        "session_id": SESSION_ID,
        "answers": {"q-single": "B"},
        "submitted": true,
        "exported": "answers-forged.eea",
    })
    .to_string()
    .into_bytes();
    let sealed = crypto::encrypt(&other_key, &plain, b"web-state").expect("加密假状态失败");
    std::fs::write(&path, sealed).expect("写假状态文件失败");

    let token = f.login_ok(STUDENT);
    let paper = f.paper_json(&token);
    assert_eq!(paper["submitted"], json!(false), "换过密钥的状态必须被忽略");
    assert_eq!(paper["answers"], json!({}), "不能把伪造的答案读进来");
}

/// 落盘的状态文件必须是密文：不含 `answers` / `submitted` / 学号等明文特征。
///
/// 为什么重要：ACL 在 Unix 上只挡「其他用户」，在 Windows 上挡「其他账户」；
/// 一旦教师把 `web-answers/` 整个拷到 U 盘或上传网盘，只有加密还能保护作答内容。
#[test]
fn state_file_on_disk_is_ciphertext() {
    let f = Fixture::new("state-cipher");

    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    let raw = std::fs::read(f.state_path()).expect("状态文件应存在");
    assert!(!raw.is_empty(), "状态文件不应为空");
    let student_text = STUDENT.to_string();
    let needles: [&[u8]; 4] = [
        b"answers",
        b"submitted",
        b"exported",
        student_text.as_bytes(),
    ];
    for needle in needles {
        assert!(
            !raw.windows(needle.len()).any(|window| window == needle),
            "状态文件里出现了明文 {:?}（文件 {} 字节）：加密没生效？",
            String::from_utf8_lossy(needle),
            raw.len()
        );
    }
}

// ---------------------------------------------------------------------------
// 4. 端口占用
// ---------------------------------------------------------------------------

/// 端口被占时给出「换端口 / 关掉占用程序」的可操作提示。
///
/// 为什么重要：这是现场启动失败最常见的原因（上一场服务没关干净），
/// 只抛 `Address already in use` 老师看不懂，也没法自己解决。
#[test]
fn port_conflict_reports_actionable_error() {
    let held = bind_listener("127.0.0.1", 0).expect("先占住一个空闲端口");
    let port = held.local_addr().expect("取本地地址").port();

    let err = bind_listener("127.0.0.1", port).expect_err("同一端口第二次绑定必须失败");
    let text = format!("{err:#}");
    assert!(
        text.contains(&port.to_string()),
        "错误里要写出具体端口，现场才知道换哪个：{text}"
    );
    assert!(
        text.contains("占用"),
        "错误里要说明是「被占用」并给出下一步：{text}"
    );
}

/// 启动横幅里的地址：通配地址要换成局域网 IP，具体地址原样用。
///
/// 为什么重要：绑 127.0.0.1 调试时若还打印局域网 IP，老师把这个地址发给学生，
/// 学生连不上，而服务端日志看起来「一切正常」。
#[test]
fn banner_host_follows_bind_address() {
    // 显式绑定：原样通告（不能把回环换成局域网地址，也不能反过来）。
    let (host, failed) = advertise_host_with(
        "127.0.0.1",
        None,
        Some(std::net::Ipv4Addr::new(10, 0, 0, 1)),
    );
    assert_eq!(host, "127.0.0.1");
    assert!(!failed);
    let (host, failed) = advertise_host_with(
        "192.168.1.5",
        None,
        Some(std::net::Ipv4Addr::new(10, 0, 0, 1)),
    );
    assert_eq!(host, "192.168.1.5", "显式 bind 的地址原样用");
    assert!(!failed);

    // 通配绑定：用探测到的地址；探测不到时如实报告失败，而不是假装成功。
    let (host, failed) = advertise_host_with(
        "0.0.0.0",
        None,
        Some(std::net::Ipv4Addr::new(172, 16, 23, 55)),
    );
    assert_eq!(host, "172.16.23.55");
    assert!(!failed);
    assert_ne!(host, "0.0.0.0", "通配地址本身不能当访问地址");

    let detected = detect_lan_ipv4();
    let (host, failed) = advertise_host_with("0.0.0.0", None, detected);
    if let Some(ip) = detected {
        assert_eq!(host, ip.to_string());
        assert!(!failed);
    } else {
        assert_eq!(host, "127.0.0.1");
        assert!(failed, "探测不到局域网地址时必须报告失败，不能静默");
    }
}

/// 限速按「真实对端 IP」分桶，而不是一个全局桶。
///
/// 为什么重要：v1.4.5 及以前 `Request.peer` 被硬编码成 `127.0.0.1`——全场所有学生
/// 共用一个登录限速桶，40 人演练里第 21 个学生起全部 429，「按 IP 限速」等于没有。
/// 这条用例走真实 TCP：监听 `0.0.0.0`，用本机的**非回环地址**连进去，断言
/// `read_request` 报出来的是那个地址，而不是硬编码的回环地址。
#[test]
fn request_peer_comes_from_the_socket() {
    use std::io::Write as _;
    use std::net::{TcpListener, TcpStream};

    let Some(target) = detect_lan_ipv4().map(|ip| ip.to_string()) else {
        // 没有非回环网卡（极少见）：这条用例没有判别力，直接返回而不是假绿。
        eprintln!("跳过：本机没有非回环地址，无法区分 127.0.0.1 与真实对端");
        return;
    };
    let listener = TcpListener::bind("0.0.0.0:0").expect("绑定监听端口");
    let port = listener.local_addr().expect("取监听地址").port();

    let mut client = TcpStream::connect((target.as_str(), port)).expect("连接自己的局域网地址");
    let (mut accepted, _) = listener.accept().expect("接受连接");
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: drill\r\n\r\n")
        .expect("发送请求");
    let expected_peer = target.parse::<IpAddr>().expect("本机地址应能解析");
    let req = match read_request(&mut accepted, None, expected_peer).expect("解析请求") {
        ReadOutcome::Request(req) => req,
        other => panic!(
            "应解析出一个请求，实际 {}",
            match other {
                ReadOutcome::Closed => "Closed",
                ReadOutcome::Oversized(_) => "Oversized",
                ReadOutcome::Chunked => "Chunked",
                ReadOutcome::BadRequest(_) => "BadRequest",
                ReadOutcome::LengthRequired => "LengthRequired",
                ReadOutcome::TimedOut => "TimedOut",
                ReadOutcome::Request(_) => unreachable!(),
            }
        ),
    };

    let expected: IpAddr = target.parse().expect("本机地址应能解析");
    assert_eq!(req.peer, expected, "peer 必须是 TCP 对端地址");
    assert_ne!(
        req.peer,
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        "不得是硬编码的回环地址（那样全场共用一个限速桶）"
    );
}

// ---------------------------------------------------------------------------
// 5. 写接口：CSRF / 鉴权 / 请求体 / qid / 容量
// ---------------------------------------------------------------------------

/// 写答案接口的各类非法请求必须各自返回准确的状态码与文案。
///
/// 为什么重要：
/// - 缺 CSRF 校验 → 任何网页都能替学生改答案；
/// - 不校验 qid 是否属于本人卷 → 可以往答题卡里塞任意键，判分与核对全乱；
/// - 把客户端格式错误报成 401/500 → 现场只会看到「保存失败」，无从排查。
#[test]
fn invalid_write_requests_return_specific_errors() {
    let f = Fixture::new("bad-write");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();

    let no_csrf =
        f.route(&put_json("/api/answer", json!({"qid": qid, "value": "B"}), peer(1)).token(&token));
    assert_status(&no_csrf, 403, "缺 CSRF 头必须 403");
    assert!(
        err_msg(&no_csrf).contains("CSRF"),
        "实际：{}",
        err_msg(&no_csrf)
    );

    let no_cookie =
        f.route(&put_json("/api/answer", json!({"qid": qid, "value": "B"}), peer(1)).csrf());
    assert_status(&no_cookie, 401, "没有登录 cookie 应 401");

    let not_json = f.route(
        &request("PUT", "/api/answer", peer(1), b"not-json".to_vec())
            .csrf()
            .token(&token),
    );
    assert_status(&not_json, 400, "请求体不是 JSON 应 400");

    let no_qid = f.route(
        &put_json("/api/answer", json!({"value": "B"}), peer(1))
            .csrf()
            .token(&token),
    );
    assert_status(&no_qid, 400, "缺 qid 应 400");
    assert!(
        err_msg(&no_qid).contains("缺少 qid"),
        "实际：{}",
        err_msg(&no_qid)
    );

    let no_value = f.route(
        &put_json("/api/answer", json!({"qid": qid}), peer(1))
            .csrf()
            .token(&token),
    );
    assert_status(&no_value, 400, "缺 value 应 400");
    assert!(
        err_msg(&no_value).contains("缺少 value"),
        "实际：{}",
        err_msg(&no_value)
    );

    let unknown = f.save(&token, "q-does-not-exist", "B");
    assert_status(&unknown, 400, "不在本人卷里的 qid 必须拒绝");
    assert!(
        err_msg(&unknown).contains("不在本卷中"),
        "实际：{}",
        err_msg(&unknown)
    );
}

/// 单题超过 1 MiB 必须 413。
///
/// 为什么重要：代码题/问答可能很长，但单题 1 MiB 已经远超任何合理的作答；
/// 不设上限的话，一个 50 MB 的请求就能让服务端内存翻倍（每连接一线程）。
#[test]
fn single_answer_over_one_mib_is_rejected() {
    let f = Fixture::new("size-single");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();

    let too_big = f.save(&token, &qid, &"x".repeat(1024 * 1024 + 1));
    assert_status(&too_big, 413, "单题超过 1 MiB 必须 413");
    assert!(
        err_msg(&too_big).contains("1024 KiB"),
        "实际：{}",
        err_msg(&too_big)
    );
}

/// 整卡累计超过 16 MiB 必须 413。
///
/// 为什么重要：单题上限挡不住「很多题各 1 MiB」——20 题就能堆到 20 MiB，
/// 而 `sweep_tick` 会克隆整份作答做锁外密封，内存会被放大一倍。
#[test]
fn whole_card_over_sixteen_mib_is_rejected() {
    // 单题上限 1 MiB，要突破整卡 16 MiB 只能靠题量：题库给 20 题、全抽。
    let f = Fixture::with_questions("size-card", 20, None);
    let token = f.login_ok(STUDENT);
    let qids = f.qids(&token);
    assert_eq!(qids.len(), 20, "抽题数应等于题库题量");

    // 前 16 题各 1 MB 直接铺进内存（见 `seed_answer` 的注释：走 HTTP 会写 136 MB 状态文件，
    // 在 Windows 上被杀毒扫描拖到 27 秒；这里要测的是 413 判定本身，不是写盘性能）。
    let chunk = "x".repeat(1_000_000); // < 1 MiB，单题合法
    for qid in &qids[..16] {
        f.seed_answer(&token, qid, &chunk);
    }
    let overflow = f.save(&token, &qids[16], &chunk);
    assert_status(&overflow, 413, "累计超过 16 MiB 必须 413");
    assert!(
        err_msg(&overflow).contains("16 MiB"),
        "实际：{}",
        err_msg(&overflow)
    );

    // 被拒绝的那份答案不能留在内存里：否则交卷时会被写进答题卡与状态文件、重启后还会被恢复，
    // 「拒绝」就成了假的（学生以为没存上，实际存上了）。
    let answers = f.paper_json(&token)["answers"].clone();
    assert!(
        answers.get(&qids[16]).is_none(),
        "413 拒绝后该题答案不得留在内存，实际：{answers}"
    );
}

/// 保存过的答案必须在**进程重启后**还在（教师机崩溃 / 断电 / 误杀进程）。
///
/// 为什么重要：v1.4.4 及以前，作答只在**交卷时**落盘，交卷前全在内存里——教师机崩一次，
/// 整场作答全丢，而文档一直写着「答案实时落盘」。这条用例模拟重启（同一批目录 + 全新
/// `App`，内存清零），重新登录后答案必须回来，且不能变成「已交卷」。
#[test]
fn answers_survive_a_restart_before_submit() {
    let mut f = Fixture::new("restart-recovery");
    let token = f.login_ok(STUDENT);
    let qids = f.qids(&token);
    assert_status(&f.save(&token, &qids[0], "B"), 200, "保存第一题应成功");
    assert_status(
        &f.save(&token, &qids[1], "第一行\n第二行"),
        200,
        "保存第二题应成功",
    );
    // 题目顺序由卷面决定，不假设题型：直接比对「重启前 / 重启后」两张卷的 answers。
    let before = f.paper_json(&token)["answers"].clone();
    assert_eq!(
        before.as_object().map_or(0, |m| m.len()),
        2,
        "保存后应有两题答案，实际：{before}"
    );
    assert!(
        f.state_path().is_file(),
        "保存后就该有加密状态文件：{}",
        f.state_path().display()
    );

    f.restart();

    let token2 = f.login_ok(STUDENT);
    let paper = f.paper_json(&token2);
    assert_eq!(paper["submitted"], false, "重启后不得变成已交卷");
    let after = paper["answers"].clone();
    assert_eq!(after, before, "重启后答案必须逐题恢复");
}

/// 事件日志必须能承受并发追加：每行都得是**完整 JSON**，不能丢行、不能拼行。
///
/// 为什么重要：交卷与保存由多个线程并发写 `events.jsonl`。v1.4.5 之前一次
/// `writeln!` 会拆成两次 `write`（正文 + 换行），并发时两行在字节层面交错——
/// 12 人同时交卷的演练里，12 条事件只有 2 条能解析，审计日志等于失效。
#[test]
fn concurrent_event_log_lines_stay_parseable() {
    let f = Fixture::new("event-log-race");
    let writers = 20;
    let per_writer = 5;
    std::thread::scope(|scope| {
        for writer in 0..writers {
            let app = Arc::clone(&f.app);
            scope.spawn(move || {
                for k in 0..per_writer {
                    app.log_event(2021001, "submit", &format!("answers-{writer}-{k}.eea"))
                        .expect("写事件日志失败");
                }
            });
        }
    });
    let events = f.events(); // 每行都 `serde_json::from_str`，解析失败会 panic
    assert_eq!(
        events.len(),
        writers * per_writer,
        "并发写事件不得丢行或拼行，实际 {} 行",
        events.len()
    );
    assert!(
        events.iter().all(|e| e["kind"] == "submit"),
        "每行都应带 kind=submit"
    );
}

/// 交卷后不能再改答案。
///
/// 为什么重要：答题卡在交卷时已经冻结落盘；若写接口还能改内存里的答案，
/// 就会出现「答题卡与状态文件不一致」，重启后又变成另一个版本。
#[test]
fn writing_after_submit_is_rejected() {
    let f = Fixture::new("after-submit");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.submit(&token), 200, "首次交卷应成功");

    let late = f.save(&token, &qid, "B");
    assert_status(&late, 409, "已交卷再改必须 409");
    assert!(
        err_msg(&late).contains("已交卷"),
        "实际：{}",
        err_msg(&late)
    );
}

/// 场次结束后不能再改答案（即使还没交卷）。
///
/// 为什么重要：到点自动收卷是后台线程做的，存在最多 15 秒的间隔；
/// 如果写接口不自己判一次窗口，学生可以在这段时间里继续改答案。
#[test]
fn writing_after_window_end_is_rejected() {
    let mut f = Fixture::new("after-window");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    f.expire_session();

    let late = f.save(&token, &qid, "B");
    assert_status(&late, 409, "窗口结束后写答案必须 409");
    assert!(
        err_msg(&late).contains("考试已结束"),
        "实际：{}",
        err_msg(&late)
    );
}

// ---------------------------------------------------------------------------
// 6. 交卷：自动收卷 / 幂等 / 断线恢复
// ---------------------------------------------------------------------------

/// 到点自动收卷必须写出答题卡、回填内存状态、记 1 条事件，且重复执行幂等。
///
/// 为什么重要：这是「学生忘了点交卷」的唯一兜底；如果它写出两份答题卡或重复记事件，
/// 收卷核对时会出现重复学生、判分表对不上。
#[test]
fn sweep_exports_expired_student_and_is_idempotent() {
    let mut f = Fixture::new("sweep");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");
    f.expire_session();

    sweep_tick(&f.app);

    let files = f.eea_files();
    assert_eq!(
        files.len(),
        1,
        "到点应收走 1 份答题卡，实际 {:?}",
        file_names(&files)
    );
    let name = files[0]
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    assert!(
        name.starts_with(&format!("answers-{STUDENT}-{SESSION_ID}-")),
        "文件名要能定位到人/场：{name}"
    );

    {
        let state = f.app.state.lock().unwrap();
        let student = state
            .students
            .get(&token)
            .expect("自动收卷后学生仍在内存里");
        assert!(student.submitted, "自动收卷后必须标记已交卷");
        assert_eq!(
            student.exported.as_deref(),
            Some(name.as_str()),
            "内存里的导出文件名要与磁盘一致"
        );
    }

    let events = f.events();
    assert_eq!(events.len(), 1, "应只记 1 条 submit 事件，实际 {events:?}");
    assert_eq!(events[0]["kind"], json!("submit"));

    sweep_tick(&f.app);
    assert_eq!(f.eea_files().len(), 1, "重复 sweep 不得写出第二份答题卡");
    assert_eq!(f.events().len(), 1, "重复 sweep 不得重复记事件");
}

/// 重复交卷必须幂等：第二次 200 + `already`，磁盘上仍只有 1 份答题卡。
///
/// 为什么重要：学生会连点交卷按钮；如果第二次报错，学生会以为没交上而反复点，
/// 现场就会堵一整排人。若第二次重新生成答题卡，还可能出现两份时间戳不同的同名文件。
#[test]
fn duplicate_submit_is_idempotent() {
    let f = Fixture::new("dup-submit");
    let token = f.login_ok(STUDENT);

    let first = f.submit(&token);
    assert_status(&first, 200, "首次交卷应成功");
    let second = f.submit(&token);
    assert_status(&second, 200, "重复交卷应返回成功");
    assert_eq!(
        json_body(&second)["already"],
        json!(true),
        "第二次必须标记 already"
    );
    assert_eq!(
        json_body(&second)["file"],
        json_body(&first)["file"],
        "两次应指向同一份答题卡"
    );
    assert_eq!(f.eea_files().len(), 1, "只应写出 1 份答题卡");
}

/// 交卷后重新登录（断线恢复）必须还原答案与「已交卷」状态。
///
/// 为什么重要：浏览器崩溃、Wi-Fi 掉线、学生换设备都会触发重新登录；
/// 如果恢复不出来，学生会看到空白卷并重新作答，而答题卡早已冻结。
#[test]
fn relogin_after_submit_restores_answers() {
    let mut f = Fixture::new("relogin");
    let token = f.login_ok(STUDENT);
    let qids = f.qids(&token);
    assert_status(&f.save(&token, &qids[0], "B"), 200, "保存单选应成功");
    assert_status(
        &f.save(&token, &qids[1], "第一行答案\n第二行答案"),
        200,
        "保存填空应成功",
    );
    let before = f.paper_json(&token);
    let answers_before = before["answers"].clone();
    assert_ne!(answers_before, json!({}), "交卷前应能读到已保存的答案");
    // 回看策略必须在**交卷时**就生效：交卷那一刻按当时策略决定会话是否跟交卷失效。
    f.set_review(common::model::StudentReviewPolicy::Free);
    assert_status(&f.submit(&token), 200, "交卷应成功");

    // 交卷后的「答案恢复」只在策略允许回看时才该发生（默认策略是仅教师可查看原卷，
    // 见 `submitted_paper_is_hidden_when_review_is_teacher_only`）。
    let again = f.login_ok(STUDENT);
    assert_ne!(again, token, "重新登录应换新 token（旧 token 被顶掉）");
    let after = f.paper_json(&again);
    assert_eq!(after["submitted"], json!(true), "重新登录后必须仍是已交卷");
    assert_eq!(after["answers"], answers_before, "答案必须与交卷前一致");
}

// ---------------------------------------------------------------------------
// 6.5 密封窗口竞态（#4）：交卷/自动收卷锁外密封期间重登
// ---------------------------------------------------------------------------

/// 锁外密封期间重登（**真实并发**）：旧 token 被顶掉后，新会话必须仍是「已交卷」，
/// 且交卷第三段按 `(学号, 场次)` 回填 `exported` / `submitted_at`。
///
/// 为什么必须盖住：旧实现在第三段只按旧 token 找 `Student`，找不到就提前返回；
/// 而登录读到的是密封前写下的旧状态文件（`submitted=false`）。结果是内存里
/// 「未交卷」、磁盘上答题卡已封存——学生刷新一下就能继续改答案并二次交卷。
#[test]
fn concurrent_relogin_during_seal_keeps_submitted_state() {
    use std::sync::Barrier;

    let mut f = Fixture::new("seal-relogin");
    let old_token = f.login_ok(STUDENT);
    assert_status(&f.save(&old_token, "q-single", "B"), 200, "保存应成功");
    // 两笔切屏：封存后计数必须冻结（与卡里的 focus_lost 一致，不能继续涨）。
    assert_status(&f.web_event(&old_token, "blur"), 200, "切屏 1");
    f.pass_switch_throttle(&old_token);
    assert_status(&f.web_event(&old_token, "hidden"), 200, "切屏 2");
    assert_eq!(f.switches_of(&old_token), 2, "封存前应有 2 次切屏");
    // 允许回看：这样「cookie 是否被换成过期」才是可断言的差异（正常路径会给会话 cookie）。
    f.set_review(common::model::StudentReviewPolicy::Free);

    let app_submit = Arc::clone(&f.app);
    let app_login = Arc::clone(&f.app);
    let submit_token = old_token.clone();

    // 密封开始/登录完成两个屏障：让「密封进行中」与「重登」真正重叠，且时序确定。
    let seal_started = Arc::new(Barrier::new(2));
    let login_done = Arc::new(Barrier::new(2));
    let _hook = HookGuard;
    {
        let started = Arc::clone(&seal_started);
        let done = Arc::clone(&login_done);
        seal_hook::set(Some(Arc::new(move |is_started: bool| {
            if is_started {
                // 这里在锁外密封阶段（不持 state 锁），允许另一个线程重登。
                started.wait();
                done.wait();
            }
        })));
    }

    let submit_thread = std::thread::spawn(move || {
        route(
            &app_submit,
            &post_json("/api/submit", json!({}), peer(1))
                .csrf()
                .token(&submit_token),
        )
    });

    // 等密封真的开始，再重登——这正是旧实现的竞态窗口。
    seal_started.wait();
    let login_resp = route(
        &app_login,
        &post_json("/api/login", json!({"student_id": STUDENT}), peer(2)).csrf(),
    );
    assert_status(&login_resp, 200, "密封期间重登必须成功");
    let new_token = token_from_cookie(&login_resp);
    assert_ne!(new_token, old_token, "重登必须换新 token");

    // 此刻密封还没完成（submit 线程被屏障挡着）：新会话必须已经是「已交卷」。
    // 这证明 login 真的用 pending_seal 纠正了旧状态文件里的 submitted=false。
    let paper = f.paper_json(&new_token);
    assert_eq!(
        paper["submitted"],
        json!(true),
        "密封进行中重登，新会话必须立即按已交卷处理（否则学生能继续作答）"
    );

    login_done.wait();
    let submit_resp = submit_thread.join().expect("交卷线程不应 panic");
    assert_status(&submit_resp, 200, "交卷应成功");
    // 旧 token 被顶掉后，交卷响应不能再把新会话 cookie 发给旧客户端。
    assert!(
        set_cookie(&submit_resp).contains("Max-Age=0"),
        "被重登顶掉后，交卷响应必须过期旧 cookie：{}",
        set_cookie(&submit_resp)
    );

    {
        let state = app_login.lock_state();
        let st = state
            .students
            .get(&new_token)
            .expect("重登后的 Student 应仍在内存");
        assert!(st.submitted, "密封完成后新会话必须已交卷");
        assert!(st.exported.is_some(), "交卷第三段必须回填 exported");
        assert!(st.submitted_at > 0, "交卷第三段必须回填 submitted_at");
        assert!(state.pending_seal.is_empty(), "封存标记必须清掉");
    }

    // 新会话不能再改答案；重复交卷幂等，且只能有一份答题卡。
    let qid = f.qids(&new_token)[0].clone();
    assert_status(&f.save(&new_token, &qid, "C"), 409, "已交卷不能再改");
    let again = f.submit(&new_token);
    assert_status(&again, 200, "重复交卷应幂等");
    assert_eq!(json_body(&again)["already"], json!(true));
    assert_eq!(f.eea_files().len(), 1, "只能有一份答题卡");

    // /api/time 也必须报告已交卷（前端据此切到「已交卷」页）。
    let time = f.route(&get_csrf("/api/time", peer(2)).token(&new_token));
    assert_status(&time, 200, "重登后取时应成功");
    assert_eq!(
        json_body(&time)["submitted"],
        json!(true),
        "/api/time 必须报告已交卷（否则页面停留在可作答状态）"
    );

    // 封存后切屏计数必须冻结在封存那一刻（不能因为重登/继续上报而涨）。
    f.pass_switch_throttle(&new_token);
    let frozen = f.web_event(&new_token, "blur");
    assert_status(&frozen, 200, "封存后上报仍应返回 200");
    assert_eq!(
        json_body(&frozen)["switches"],
        json!(2),
        "封存后切屏计数必须冻结在 2（与卡里的 focus_lost 一致）"
    );

    // 磁盘状态文件也必须是 submitted=true：重启后不能回到可作答状态。
    let disk = f
        .app
        .load_state(STUDENT, SESSION_ID)
        .expect("状态文件应存在");
    assert!(disk.submitted, "磁盘状态必须是已交卷");
    assert!(disk.exported.is_some(), "磁盘状态必须带导出文件名");
}

/// `now == end` 的自动收卷集成用例：边界那一秒必须真的冻结（不是只有纯函数断言）。
///
/// 不 sleep：直接把窗口改成 `end = 当前秒`，`sweep_tick` 内部 `now >= end` 必成立；
/// 与客户端 `[start, end)` 同口径。
#[test]
fn sweep_freezes_when_now_equals_window_end() {
    let mut f = Fixture::new("freeze-at-end");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");

    let now = f.app.now();
    // 窗口 [now-600, now)：此刻 now == end，按半开区间必须算「已结束」。
    f.set_window(now.saturating_sub(600), now);
    sweep_tick(&f.app);

    let files = f.eea_files();
    assert_eq!(
        files.len(),
        1,
        "now == end 必须触发自动收卷，实际 {files:?}"
    );
    let state = f.app.state.lock().unwrap();
    let st = state.students.get(&token).expect("学生应仍在内存");
    assert!(st.submitted, "收卷后必须标记已交卷");
    assert!(st.exported.is_some(), "收卷后必须回填导出文件名");
    assert!(state.pending_seal.is_empty(), "封存标记必须清掉");
}

/// 到点补交回归：交卷**不受场次时间窗限制**（自动收卷失败时的补救手段），
/// 到点后提交仍必须把已保存的答案封存进答题卡，且只写一份。
#[test]
fn late_submit_after_window_end_is_still_sealed() {
    let mut f = Fixture::new("late-submit");
    let token = f.login_ok(STUDENT);
    // 用单选 q-single：答案不会被 normalize 成 JSON 数组，断言更直观。
    let qid = f
        .qids(&token)
        .into_iter()
        .find(|qid| qid == "q-single")
        .expect("测试卷里应有 q-single");
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");
    f.expire_session();

    let resp = f.submit(&token);
    assert_status(&resp, 200, "到点后补交必须成功（交卷不受时间窗限制）");
    let files = f.eea_files();
    assert_eq!(files.len(), 1, "补交应写出 1 份答题卡");
    let bytes = std::fs::read(&files[0]).expect("读答题卡");
    let sheet = common::answer_sheet::open(&f.app.k_manifest, &bytes).expect("补交的卡必须可解密");
    assert!(sheet.submitted, "补交的卡必须是已冻结状态");
    let idx = sheet.index_of(&qid).expect("卡里应有 q-single");
    assert_eq!(
        sheet.answers[idx].as_deref(),
        Some("B"),
        "补交必须带上到点前保存的答案：qid={qid} answers={:?}",
        sheet.answers
    );

    // 之后 sweep 不得重复收卷/写出第二份。
    sweep_tick(&f.app);
    assert_eq!(f.eea_files().len(), 1, "已交卷后 sweep 不得重复收卷");
}

// ---------------------------------------------------------------------------
// 7. 读接口与首页
// ---------------------------------------------------------------------------

/// 未登录读接口 401；首页可访问且是 HTML。
///
/// 为什么重要：首页就是登录页，它 404/500 等于全场进不来；
/// 而 `/api/paper`、`/api/time` 若在未登录时返回 200，就等于把接口当公开读。
#[test]
fn unauthenticated_reads_and_index_page() {
    let f = Fixture::new("unauth");

    for path in ["/api/paper", "/api/time"] {
        let resp = f.route(&get(path, peer(1)));
        assert_status(&resp, 401, &format!("未登录访问 {path} 必须 401"));
    }

    let index = f.route(&get("/", peer(1)));
    assert_status(&index, 200, "首页应可访问（它就是登录页）");
    assert!(
        index.content_type.contains("text/html"),
        "首页必须是 HTML，实际 {}",
        index.content_type
    );
    assert!(
        !index.body.is_empty(),
        "首页内容不应为空（内嵌资源丢了会导致白屏）"
    );
}

/// 只读接口也必须带 `X-EES-CSRF: 1`：否则学生把地址栏直接指向 `/api/paper`
/// 就能拿到全卷题干/选项 JSON，绕过网页端防复制；`/api/time` 同理（会泄露
/// 会话存活与切屏次数）。
///
/// 顺序固定为「先 cookie 401、再 CSRF 403」：未登录时即使不带头也返回 401，
/// 不把「这个接口要用会话」与「有会话但缺头」两种失败混在一起。
#[test]
fn paper_and_time_require_csrf_header() {
    let f = Fixture::new("read-csrf");
    let token = f.login_ok(STUDENT);
    for path in ["/api/paper", "/api/time"] {
        // 未登录 + 无头：401（先验会话）。
        let anon = f.route(&get(path, peer(1)));
        assert_status(&anon, 401, &format!("未登录访问 {path} 必须 401"));

        // 已登录 + 无头：403，且文案与既有 CSRF 失败一致。
        let no_header = f.route(&get(path, peer(1)).token(&token));
        assert_status(
            &no_header,
            403,
            &format!("已登录但缺 CSRF 头访问 {path} 必须 403"),
        );
        assert_eq!(err_msg(&no_header), "缺少 CSRF 头");

        // 已失效 token + 无头：仍是 401（会话优先级高于 CSRF，与既有测试语义一致）。
        let stale = f.route(&get(path, peer(1)).token("deadbeef"));
        assert_status(
            &stale,
            401,
            &format!("失效会话访问 {path} 必须 401（不能被缺头 403 盖住）"),
        );

        // 已登录 + 带头：200。
        let ok = f.route(&get_csrf(path, peer(1)).token(&token));
        assert_status(&ok, 200, &format!("带 CSRF 头访问 {path} 应成功"));
    }
}

// ---------------------------------------------------------------------------
// 8. 自动收卷不在锁内密封（v1.4.4 的锁分段回归）
// ---------------------------------------------------------------------------

/// 自动收卷的「加密 + 写盘」不得持有 `App::state` 锁。
///
/// 为什么重要：v1.4.3 及以前 `sweep_tick` 是一把锁从收集做到冻结，冻结一个人要做
/// AES-GCM + 两次写盘 + 一次 ACL 调用；这期间**所有学生**的每次请求都堵在锁上，
/// 50 人同场时表现为「页面点了没反应」，日志里什么都没有。
///
/// 这条用例不靠计时：`main.rs` 的 `seal_hook` 在进入密封阶段时回调一次，
/// 观察器在同线程里 `try_lock`——自己持着锁时必然 `Err`，所以旧实现必红、新实现必绿。
#[test]
fn automatic_export_does_not_hold_state_lock() {
    let mut f = Fixture::new("sweep-lock");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");
    f.expire_session();

    let seen = Arc::new(AtomicBool::new(false));
    let lock_free = Arc::new(AtomicBool::new(false));
    {
        let app = Arc::clone(&f.app);
        let seen_at_seal = Arc::clone(&seen);
        let free_at_seal = Arc::clone(&lock_free);
        let _hook = HookGuard;
        seal_hook::set(Some(Arc::new(move |started: bool| {
            if started {
                seen_at_seal.store(true, Ordering::SeqCst);
                // 同线程持锁时 try_lock 必然失败，所以这里存的是「进入密封那一刻锁是否空闲」。
                free_at_seal.store(app.state.try_lock().is_ok(), Ordering::SeqCst);
            }
        })));
        sweep_tick(&f.app);
    }

    assert!(
        seen.load(Ordering::SeqCst),
        "sweep 必须真的走到密封阶段，否则这条断言是空转的"
    );
    assert!(
        lock_free.load(Ordering::SeqCst),
        "密封阶段不得持有 App::state 锁（旧实现「锁内冻结」在这里会是 false）"
    );
    assert_eq!(f.eea_files().len(), 1, "自动收卷仍应写出答题卡");
}

// ---------------------------------------------------------------------------
// 9. 窗口边界 / 收卷退避 / 写盘时序 / 请求体上限（v1.4.8）
// ---------------------------------------------------------------------------

/// 场次窗口是右开区间：`now == end` 必须算「已结束」。
///
/// 为什么单独测：改前服务端用 `now > end`、客户端用 `[start, end)`，同一秒两端
/// 判定相反（网页端能比离线端多答一秒）。边界只能靠纯函数断言，sleep 卡秒会飘。
#[test]
fn window_boundaries_are_half_open() {
    assert!(window_open(100, 100, 200), "start 那一秒算开着");
    assert!(window_open(199, 100, 200), "end 前 1 秒仍开着");
    assert!(!window_open(200, 100, 200), "end 那一秒必须算结束");
    assert!(!window_open(99, 100, 200), "start 之前不算");
    assert!(!window_open(201, 100, 200));
}

/// 集成层确认：窗口到点后登录被拒（`expire_session` 覆盖 end < now，这里覆盖 end ≤ now）。
#[test]
fn login_rejected_after_window_end() {
    let mut f = Fixture::new("window-end-login");
    let now = unix_now();
    f.set_window(now.saturating_sub(600), now);
    // 睡到下一整秒，确保 app.now() >= end（场次时间只有整秒精度）。
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_status(&f.login(STUDENT), 401, "窗口结束后必须拒绝登录");
}

/// 自动收卷失败的退避：15→30→60→120→240→300 封顶。
#[test]
fn finalize_backoff_grows_then_caps() {
    assert_eq!(backoff_secs(1), 30);
    assert_eq!(backoff_secs(2), 60);
    assert_eq!(backoff_secs(3), 120);
    assert_eq!(backoff_secs(4), 240);
    assert_eq!(backoff_secs(5), 300);
    assert_eq!(backoff_secs(99), 300, "封顶 5 分钟");
}

/// 交卷之后，任何「未交卷」快照都不许再落盘。
///
/// 为什么：保存与交卷都在锁外写盘，保存的快照若后落地，会把「已交卷」覆盖回
/// 「未交卷」——重启后学生回到可编辑状态，已冻结的卡还会被同名校验覆盖。
#[test]
fn stale_snapshot_cannot_overwrite_submitted_state() {
    let f = Fixture::new("stale-snapshot");
    let token = f.login_ok(STUDENT);
    assert_status(&f.submit(&token), 200, "首次交卷应成功");

    let answers = BTreeMap::from([("q-single".to_string(), "B".to_string())]);
    let outcome = f
        .app
        .persist_state(
            Some(&token),
            STUDENT,
            SESSION_ID,
            &answers,
            false,
            None,
            0,
            false,
            true,
            // 测试的是「交卷后旧快照被丢弃」：序号取一个普通值即可（交卷后的
            // submitted 复查会先命中）。
            1,
        )
        .expect("写盘不应报错");
    assert_eq!(
        outcome,
        PersistOutcome::SkippedSubmitted,
        "交卷后旧快照必须被丢弃"
    );

    let restored = f
        .app
        .load_state(STUDENT, SESSION_ID)
        .expect("状态文件应存在");
    assert!(restored.submitted, "磁盘状态必须还是已交卷");
    assert!(restored.exported.is_some(), "导出的文件名必须在");
}

/// 「已交卷」的幂等分支要校验卡文件完整性，不能只看文件是否存在。
#[test]
fn sheet_file_validity_requires_magic() {
    let f = Fixture::new("sheet-magic");
    let dir = f.app.answers_dir.clone();
    std::fs::create_dir_all(&dir).expect("建目录");

    let good = dir.join("good.eea");
    // 必须是**真正可打开**的卡：只造「魔数 + 0」正是旧实现漏掉的场景。
    let sheet = common::answer_sheet::AnswerSheet {
        version: common::answer_sheet::VERSION,
        student_id: STUDENT,
        session_id: SESSION_ID,
        paper_fingerprint: "0".repeat(common::answer_sheet::FP_LEN),
        qids: vec!["q-single".to_string()],
        answers: vec![Some("B".to_string())],
        updated_unix: unix_now(),
        submitted: false,
        submitted_unix: None,
        // 旧卡没有该字段时 serde 默认 0；这里的全字段字面量必须显式给（#3）。
        focus_lost: 0,
        chosen_code_languages: Default::default(),
    };
    let sealed = common::answer_sheet::seal(&f.app.k_manifest, &sheet).expect("密封测试卡");
    std::fs::write(&good, &sealed).expect("写卡");
    assert!(is_valid_sheet(&f.app, &good), "真实卡应判定有效");

    let magic_only = dir.join("magic-only.eea");
    let mut bytes = Vec::from(&common::answer_sheet::MAGIC[..]);
    bytes.extend_from_slice(&[0u8; 32]);
    std::fs::write(&magic_only, &bytes).expect("写只有魔数的文件");
    assert!(
        !is_valid_sheet(&f.app, &magic_only),
        "只有魔数的截断卡必须判无效（否则学生永远交不了卷）"
    );

    let bad = dir.join("bad.eea");
    std::fs::write(&bad, b"NOTASHEET").expect("写坏卡");
    assert!(!is_valid_sheet(&f.app, &bad), "魔数不对必须判无效");

    let short = dir.join("short.eea");
    std::fs::write(&short, b"EES").expect("写半截卡");
    assert!(!is_valid_sheet(&f.app, &short), "半截卡必须判无效");

    assert!(
        !is_valid_sheet(&f.app, &dir.join("missing.eea")),
        "不存在必须判无效"
    );
}

/// 请求体超过上限：回 413，而不是把连接直接掐掉。
#[test]
fn oversized_body_gets_413() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    let f = Fixture::new("oversize-body");
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    let (server_side, _) = listener.accept().expect("accept");

    // 只发头，不发 body：服务端应在读到 Content-Length 时就决定 413。
    let head = format!(
        "POST /api/login HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_DEFAULT + 1
    );
    client.write_all(head.as_bytes()).expect("写请求头");
    handle(Arc::clone(&f.app), server_side).expect("处理请求");

    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("读响应");
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        text.starts_with("HTTP/1.1 413"),
        "超限必须回 413，实际：{}",
        &text[..text.len().min(80)]
    );
}

/// `Transfer-Encoding: chunked` 回 411（明确告诉客户端带 Content-Length）。
#[test]
fn chunked_body_gets_411() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    let f = Fixture::new("chunked-body");
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    let (server_side, _) = listener.accept().expect("accept");

    client
        .write_all(
            b"POST /api/login HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        )
        .expect("写请求");
    handle(Arc::clone(&f.app), server_side).expect("处理请求");

    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("读响应");
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        text.starts_with("HTTP/1.1 411"),
        "chunked 必须回 411，实际：{}",
        &text[..text.len().min(80)]
    );
}

// ---------------------------------------------------------------------------
// 10. v1.4.9：严格时间接线 / 坏卡重写 / 保存与交卷的真实交错
// ---------------------------------------------------------------------------

/// 造一个 header 里的场次（只填与本组用例有关的字段）。
fn session_header(id: u32, start: &str, end: &str) -> container::SessionHeader {
    container::SessionHeader {
        session_id: id,
        start: start.into(),
        end: end.into(),
        data_off: 0,
        data_len: 0,
        envelopes: Vec::new(),
    }
}

/// 运行期也必须拒绝「没有时区偏移」的场次时间。
///
/// 为什么：`parse_rfc3339` 把无偏移时间当 UTC，UTC+8 的考场会整体偏 8 小时
/// （早开/晚收）且不报错。构建期有 `has_explicit_offset` 兜底，但按已接受风险
/// R-04 重加密过 header 的包会绕过它——运行期必须是同一口径。
#[test]
fn session_windows_reject_times_without_offset() {
    let bad = vec![session_header(
        7,
        "2026-12-20T09:00:00",
        "2026-12-20T11:00:00",
    )];
    let err = windows_from_sessions(&bad).expect_err("无时区偏移必须报错");
    assert!(err.contains("场次 #7"), "报错要带场次号：{err}");
    assert!(err.contains("+08:00"), "报错要给出写法示例：{err}");

    let reversed = vec![session_header(
        3,
        "2026-12-20T11:00:00+08:00",
        "2026-12-20T09:00:00+08:00",
    )];
    let err = windows_from_sessions(&reversed).expect_err("结束早于开始必须报错");
    assert!(err.contains("晚于"), "报错要说清原因：{err}");

    let ok = vec![session_header(
        1,
        "2026-12-20T09:00:00+08:00",
        "2026-12-20T11:00:00+08:00",
    )];
    let windows = windows_from_sessions(&ok).expect("带偏移应能解析");
    assert_eq!(windows.len(), 1);
}

/// 状态说「已交卷」但卡被截断时，下一次交卷必须**重写**而不是回 `already`。
///
/// 为什么：断电可能留下「魔数对、内容截断」的文件；只比魔数就会把它当有效，
/// 学生永远交不了卷、教师收卷时又打不开。
#[test]
fn broken_sheet_gets_re_exported_on_next_submit() {
    let f = Fixture::new("broken-sheet");
    let token = f.login_ok(STUDENT);
    let qid = f.qids(&token)[0].clone();
    assert_status(&f.save(&token, &qid, "B"), 200, "保存应成功");

    let first = f.submit(&token);
    assert_status(&first, 200, "首次交卷应成功");
    let name = body_json(&first)
        .get("file")
        .and_then(|f| f.as_str())
        .map(str::to_string)
        .expect("首次交卷应返回文件名");
    let path = f.app.answers_dir.join(&name);
    assert!(is_valid_sheet(&f.app, &path), "首次交卷应写出可打开的卡");

    // 模拟断电留下的半截文件：魔数在、内容没了。
    let mut bytes = Vec::from(&common::answer_sheet::MAGIC[..]);
    bytes.extend_from_slice(&[0u8; 32]);
    std::fs::write(&path, &bytes).expect("写坏卡");

    let second = f.submit(&token);
    assert_status(&second, 200, "坏卡时应重写并返回成功");
    let json = body_json(&second);
    assert!(
        json.get("already").is_none(),
        "坏卡不能走 already 分支：{json}"
    );
    assert!(is_valid_sheet(&f.app, &path), "重写后的卡必须能打开");
}

/// 并发保存与交卷：交错任意，磁盘最终必须是「已交卷」，且卡可打开。
///
/// 为什么：`persist_state` 的复查分支有单测，但真实交错（保存已过复查 → 交卷落盘
/// → 保存再写）没有任何用例固定过；这条用多线程把交错跑出来。
#[test]
fn concurrent_saves_and_a_submit_leave_a_submitted_state() {
    let f = Fixture::new("save-submit-race");
    let token = f.login_ok(STUDENT);
    let qids = f.qids(&token);
    let app = Arc::clone(&f.app);

    std::thread::scope(|scope| {
        for (index, qid) in qids.iter().enumerate().take(4) {
            let app = Arc::clone(&app);
            let token = token.clone();
            let qid = qid.clone();
            scope.spawn(move || {
                for round in 0..25 {
                    let req = put_json(
                        "/api/answer",
                        json!({"qid": qid, "value": format!("{index}-{round}")}),
                        peer(1),
                    )
                    .csrf()
                    .token(&token);
                    let resp = route(&app, &req);
                    // 交卷之后返回 409 是预期；同一学生短时间 100 次保存会撞上
                    // 「每生保存限速」返回 429（v1.13.4 新增，见 SAVE_RATE_MAX），
                    // 也是预期。其它状态码都是缺陷。本用例的硬断言在下面：最终磁盘
                    // 状态必须是已交卷、卡必须可打开——限速不改变这两个不变量。
                    assert!(
                        resp.status == 200 || resp.status == 409 || resp.status == 429,
                        "保存只能是 200 / 409 / 429，实际 {}",
                        resp.status
                    );
                }
            });
        }
        // 与保存同时发起交卷。
        let app_submit = Arc::clone(&app);
        let token_submit = token.clone();
        scope.spawn(move || {
            for _ in 0..3 {
                let req = post_json("/api/submit", json!({}), peer(1))
                    .csrf()
                    .token(&token_submit);
                let resp = route(&app_submit, &req);
                assert!(resp.status == 200, "交卷应成功，实际 {}", resp.status);
            }
        });
    });

    let restored = f
        .app
        .load_state(STUDENT, SESSION_ID)
        .expect("状态文件应存在");
    assert!(restored.submitted, "并发之后磁盘状态必须仍是已交卷");
    let name = restored.exported.expect("必须记录了导出的文件名");
    assert!(
        is_valid_sheet(&f.app, &f.app.answers_dir.join(&name)),
        "并发之后答题卡必须仍可打开"
    );
}

/// 413 必须在**客户端已经把 body 推进内核缓冲**时也能读到。
///
/// 为什么：回完 413 直接 close 会发 RST，客户端可能只看到「连接被重置」。
/// `drain_briefly` 把剩余数据读掉；这条用例真的把 body 发出去再读响应。
#[test]
fn oversized_request_still_gets_a_readable_413() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    let f = Fixture::new("oversize-with-body");
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    let (server_side, _) = listener.accept().expect("accept");

    // 故意多发 128 KiB body：既超上限，也确实进了对端接收缓冲。
    let body = vec![b'x'; 128 * 1024];
    let head = format!(
        "POST /api/login HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    client.write_all(head.as_bytes()).expect("写请求头");
    // 服务端会在读到长度后立刻回 413；body 由内核缓冲着。
    let mut client_writer = client.try_clone().expect("复制句柄");
    let sender = std::thread::spawn(move || {
        let _ = client_writer.write_all(&body);
    });

    handle(Arc::clone(&f.app), server_side).expect("处理请求");
    let _ = sender.join();

    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("读响应");
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        text.starts_with("HTTP/1.1 413"),
        "超限必须回可读的 413，实际：{}",
        &text[..text.len().min(80)]
    );
}

// ---------------------------------------------------------------------------
// 11. v1.4.11：网页端 ① 重登显示 JSON / ③ 回看策略
// ---------------------------------------------------------------------------

/// `paper` 必须同时给出「存储值」和「显示值」：填空/改错的存储是 JSON。
///
/// 为什么：网页端把 `answers` 直接塞进 textarea，学生重登/刷新后会看到
/// `["a","b"]`，一改就被二次编码，那题必错。
#[test]
fn paper_exposes_display_text_for_fill_and_fix() {
    let f = Fixture::new("answer-text");
    let token = f.login_ok(STUDENT);
    assert_status(
        &f.save(&token, "q-fill", "第一空\n第二空"),
        200,
        "保存应成功",
    );

    let data = f.paper_json(&token);
    let raw = data["answers"]["q-fill"]
        .as_str()
        .expect("存储值必须是字符串");
    assert!(raw.starts_with('['), "存储值应是 JSON 数组，实际 {raw}");
    assert_eq!(
        data["answer_text"]["q-fill"].as_str(),
        Some("第一空\n第二空"),
        "显示值必须是学生输入的样子，而不是 JSON"
    );
}

/// 默认策略（仅教师可查看原卷）：交卷后会话随交卷失效（401），且不下发卷面。
///
/// v1.13.4 起不再返回「200 + paper=null + 续期 cookie」：只清 cookie 而服务端 token
/// 仍有效，等于交卷后还能拿会话调接口到 2 小时（v1.13.3 检视 P3-02）。
#[test]
fn submitted_paper_is_hidden_when_review_is_teacher_only() {
    let f = Fixture::new("review-none");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    let resp = f.route(&get_csrf("/api/paper", peer(1)).token(&token));
    assert_status(&resp, 401, "交卷后会话必须立即失效");
    assert!(
        !String::from_utf8_lossy(&resp.body).contains("q-single"),
        "401 响应里不得带卷面/答案"
    );
    assert!(
        set_cookie(&resp).contains("Max-Age=0"),
        "必须回过期 cookie（让浏览器丢掉旧 token）：{}",
        set_cookie(&resp)
    );
}

/// 策略为「允许回看」且未到结束时间：交卷后仍可看到卷面（只读）。
#[test]
fn submitted_paper_is_visible_when_review_is_free() {
    let mut f = Fixture::new("review-free");
    // 回看策略必须在**交卷前**设置：交卷那一刻按当时的策略决定会话是否失效。
    f.set_review(common::model::StudentReviewPolicy::Free);
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    let data = f.paper_json(&token);
    assert_eq!(data["review"], "free");
    assert!(!data["paper"].is_null(), "允许回看时必须下发卷面");
    assert_eq!(data["answer_text"]["q-single"].as_str(), Some("B"));
}

/// 填空的存储/显示必须互逆，且按 `blank_count` 补齐。
///
/// 学生只填前两空时长度会短于期望值；补齐后判分口径与离线端一致（缺的算错），
/// 也不会因为 textarea 的尾随换行被 `lines()` 丢掉。
#[test]
fn fill_answer_text_round_trips_with_blank_count() {
    let item = picker::PaperItem {
        id: "q-fill".into(),
        qtype: "fill".into(),
        stem: String::new(),
        options: Vec::new(),
        body: common::model::QuestionBody::Template {
            template: "____①____ ____②____ ____③____".into(),
            blank_count: 3,
        },
        code_languages: Vec::new(),
        samples: Vec::new(),
        score: 2,
    };
    let stored = answer_parse::normalize(&item, "a\nb").expect("填空格式合法");
    assert_eq!(stored, r#"["a","b",""]"#, "不足 blank_count 必须补齐");
    assert_eq!(answer_text(&item, &stored), "a\nb\n");
    // 再存一次必须稳定（幂等），否则学生每改一次就会多一个空
    assert_eq!(
        answer_parse::normalize(&item, &answer_text(&item, &stored)).expect("回显再解析应成功"),
        stored
    );
}

// ---------------------------------------------------------------------------
// 12. v1.4.12：会话 cookie（60 分钟滑动续期 / 提交即失效 / 退出即失效）
// ---------------------------------------------------------------------------

/// 取响应里的 `Set-Cookie`（没有就返回空串）。
fn set_cookie(resp: &Response) -> String {
    resp.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// 登录必须下发「60 分钟、HttpOnly、SameSite=Strict」的 cookie。
///
/// 为什么是 60 分钟而不是会话 cookie：关掉浏览器就没了的话，学生重开要重新输学号；
/// 为什么不是「直到考试结束」：共享设备上会留下一个长期可续的会话。
#[test]
fn login_cookie_has_one_hour_ttl() {
    let f = Fixture::new("cookie-ttl");
    let resp = f.login(STUDENT);
    assert_status(&resp, 200, "登录应成功");
    let cookie = set_cookie(&resp);
    assert!(
        cookie.contains("Max-Age=3600"),
        "必须带 60 分钟 TTL：{cookie}"
    );
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
}

/// 前端每 15 秒轮询 `/api/time`，响应里必须顺带续期——否则 2 小时的考试会在
/// 第 60 分钟被 TTL 掐断（学生莫名其妙被要求重新登录）。
#[test]
fn time_poll_refreshes_the_session_cookie() {
    let f = Fixture::new("cookie-slide");
    let token = f.login_ok(STUDENT);
    let resp = f.route(&get_csrf("/api/time", peer(1)).token(&token));
    assert_status(&resp, 200, "取时应成功");
    let cookie = set_cookie(&resp);
    assert!(cookie.contains("Max-Age=3600"), "取时应续期：{cookie}");
    assert!(
        cookie.contains(&token),
        "续期的必须是同一个 token：{cookie}"
    );
}

/// 默认策略（仅教师可查看原卷）：交卷后会话立即失效。
#[test]
fn submit_expires_the_session_cookie() {
    let f = Fixture::new("cookie-submit");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    let resp = f.submit(&token);
    assert_status(&resp, 200, "交卷应成功");
    let cookie = set_cookie(&resp);
    assert!(cookie.contains("Max-Age=0"), "交卷后必须失效：{cookie}");
}

/// 允许回看时，交卷后会话保持（否则学生交完就看不到自己写的）。
#[test]
fn submit_keeps_the_cookie_when_review_is_free() {
    let mut f = Fixture::new("cookie-submit-free");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    f.set_review(common::model::StudentReviewPolicy::Free);
    let resp = f.submit(&token);
    assert_status(&resp, 200, "交卷应成功");
    let cookie = set_cookie(&resp);
    assert!(
        cookie.contains("Max-Age=3600"),
        "允许回看时必须保持会话：{cookie}"
    );
}

/// 退出：清 cookie，并把 token 从内存删掉（旧 cookie 立刻 401）。
#[test]
fn logout_clears_cookie_and_invalidates_token() {
    let f = Fixture::new("cookie-logout");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");

    let out = f.route(
        &post_json("/api/logout", json!({}), peer(1))
            .csrf()
            .token(&token),
    );
    assert_status(&out, 200, "退出应成功");
    assert!(
        set_cookie(&out).contains("Max-Age=0"),
        "退出必须清 cookie：{}",
        set_cookie(&out)
    );

    // 旧 token 立刻失效；答案在磁盘上，重登后仍在。
    let after = f.route(&request("GET", "/api/paper", peer(1), Vec::new()).token(&token));
    assert_status(&after, 401, "退出后旧 token 必须失效");
    let again = f.login_ok(STUDENT);
    let data = f.paper_json(&again);
    assert_eq!(
        data["answer_text"]["q-single"].as_str(),
        Some("B"),
        "退出不影响已保存的答案"
    );
}

/// 退出也要求 CSRF 头（否则任意网页都能把学生踢下线）。
#[test]
fn logout_requires_csrf() {
    let f = Fixture::new("cookie-logout-csrf");
    let token = f.login_ok(STUDENT);
    let resp = f.route(&post_json("/api/logout", json!({}), peer(1)).token(&token));
    assert_status(&resp, 403, "没有 CSRF 头必须拒绝");
    // 会话仍然可用
    assert_status(
        &f.route(&get_csrf("/api/paper", peer(1)).token(&token)),
        200,
        "被拒的退出不应影响会话",
    );
}

// ---------------------------------------------------------------------------
// 13. v1.5.0：TLS（自签证书 + 握手 + Secure cookie）
// ---------------------------------------------------------------------------

/// TLS 端到端：自签证书 → 客户端只信任这张证书 → 握手 → 登录请求走得通。
///
/// 这条用例同时验证三件容易错的事：
/// 1) 证书能被 rustls 客户端验证（SAN 含 IP、EKU 是 serverAuth）；
/// 2) `serve()` 在泛化到 `Read + Write` 后仍然正常处理 HTTP；
/// 3) TLS 模式下会话 cookie 带 `Secure`。
#[test]
fn tls_end_to_end_login_works() {
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr as StdIpAddr, Ipv4Addr, TcpListener};

    use rustls::pki_types::ServerName;

    // 注意：证书目录不能和 Fixture 的目录同名——Fixture::new 会先 remove_dir_all。
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/server-tests")
        .join(format!("tls-certs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let mut f = Fixture::new("tls-e2e");
    f.set_secure_cookies(true);
    let hosts = vec!["127.0.0.1".to_string()];
    let material = tls::load_or_generate(&dir, &hosts, 30).expect("生成自签证书");

    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let app = Arc::clone(&f.app);
    let server_config = Arc::clone(&material.config);
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("设超时");
        let conn = rustls::ServerConnection::new(server_config).expect("服务端 TLS 会话");
        let mut tls = rustls::StreamOwned::new(conn, stream);
        serve(&app, &mut tls, StdIpAddr::V4(Ipv4Addr::LOCALHOST), None).expect("处理请求");
    });

    // 客户端：根证书只放这一张自签证书（等价于学生点了「继续」之后的状态）
    let mut roots = rustls::RootCertStore::empty();
    let cert_pem = std::fs::read(&material.cert_path).expect("读证书");
    for cert in rustls_pemfile::certs(&mut &cert_pem[..]) {
        roots.add(cert.expect("证书可解析")).expect("加入根证书");
    }
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from("127.0.0.1").expect("服务器名");
    let conn = rustls::ClientConnection::new(Arc::new(client_config), server_name)
        .expect("客户端 TLS 会话");
    let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("连接");
    tcp.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("设超时");
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    let body = json!({"student_id": STUDENT}).to_string();
    let request = format!(
        "POST /api/login HTTP/1.1\r\nHost: 127.0.0.1\r\nX-EES-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(request.as_bytes()).expect("写请求");

    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&chunk[..n]);
                // 收到完整响应体就够断言了（服务端是 Connection: close，读到 EOF 也行）
                if response.windows(2).any(|w| w == b"\r\n\r\n") && response.len() > 200 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    server.join().expect("服务端线程");

    let text = String::from_utf8_lossy(&response).to_string();
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "TLS 上的登录应成功，实际响应：{}",
        &text[..text.len().min(120)]
    );
    assert!(text.contains("ees_token="), "应下发会话 cookie");
    assert!(
        text.contains("; Secure"),
        "TLS 模式下 cookie 必须带 Secure：{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `Secure` 只在 TLS 模式下出现（明文模式下带 Secure 会让 cookie 永远发不出去）。
#[test]
fn secure_cookie_flag_follows_tls_mode() {
    let mut f = Fixture::new("cookie-secure");
    let token = f.login_ok(STUDENT);
    assert!(
        !set_cookie(&f.login(STUDENT)).contains("; Secure"),
        "明文模式不应带 Secure"
    );
    f.set_secure_cookies(true);
    let cookie = session_cookie(&f.app, &token);
    assert!(
        cookie.contains("; Secure"),
        "TLS 模式必须带 Secure：{cookie}"
    );
    let expired = expired_session_cookie(&f.app);
    assert!(
        expired.contains("; Secure"),
        "失效 cookie 也要带 Secure：{expired}"
    );
}

/// 明文 301 端口必须只回跳转，不能返回页面或数据。
///
/// 直接调生产函数 `handle_redirect_stream`——复制一份跳转逻辑来测等于没测。
#[test]
fn redirect_port_only_redirects() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        handle_redirect_stream(&mut stream, "127.0.0.1", 8443, &["127.0.0.1".to_string()]);
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    client
        .write_all(b"GET /api/paper HTTP/1.1\r\nHost: t\r\n\r\n")
        .expect("写请求");
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("读响应");
    server.join().expect("线程");
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(text.starts_with("HTTP/1.1 301"), "必须 301：{text}");
    assert!(
        text.contains("Location: https://127.0.0.1:8443/api/paper"),
        "跳转目标要保留路径：{text}"
    );
    assert!(!text.contains("<!doctype"), "明文端口不得返回页面：{text}");
}

// ---------------------------------------------------------------------------
// 14. v1.5.1：安全响应头 / TLS 走 handle() / 明文打 TLS 端口 / time 的 submitted
// ---------------------------------------------------------------------------

/// 生成一张测试用证书并返回配置（放 target/ 下，和 Fixture 的目录不同名）。
/// 测试用 TLS 材料：`Drop` 时清掉临时目录（以前每次跑测试都留一套证书）。
struct TestTls {
    config: Arc<rustls::ServerConfig>,
    cert_path: std::path::PathBuf,
    dir: std::path::PathBuf,
}

impl Drop for TestTls {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn test_tls(tag: &str) -> TestTls {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/server-tests")
        .join(format!("tls-cfg-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let material = tls::load_or_generate(&dir, &["127.0.0.1".to_string()], 30).expect("生成证书");
    TestTls {
        config: Arc::clone(&material.config),
        cert_path: material.cert_path,
        dir,
    }
}

/// 只信这张自签证书的客户端配置（真校验证书，不是跳过）。
///
/// 直接接收证书路径：以前按 `tag` 重新拼目录，改名/改目录就会静默读到不存在的文件。
fn trusting_client_config(cert_path: &std::path::Path) -> rustls::ClientConfig {
    let pem = std::fs::read(cert_path).expect("读测试证书");
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pemfile::certs(&mut &pem[..]) {
        roots.add(cert.expect("证书可解析")).expect("加入根证书");
    }
    rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// 所有响应（含 4xx）都必须带安全响应头。
///
/// CSP 能上到 `script-src 'self'` 的前提是页面不再有行内脚本——
/// 这也是为什么把 `app.js`/`app.css` 拆成独立资源。
#[test]
fn every_response_carries_security_headers() {
    for response in [
        Response::json(200, json!({"ok": true})),
        Response::error(413, "太大"),
        Response::error(411, "分块"),
        Response::error(401, "未登录"),
        Response::error(500, "内部错误"),
    ] {
        let mut buf: Vec<u8> = Vec::new();
        write_response(&mut buf, response).expect("写响应");
        let text = String::from_utf8_lossy(&buf).to_string();
        // 直接断言常量本身，而不是抄一份字面量：CSP 收紧时这里自动跟上
        // （v1.5.1 就因为测试里抄了旧字面量，CI 才抓到「收紧了但测试没跟上」）。
        for header in [
            format!("Content-Security-Policy: {CONTENT_SECURITY_POLICY}"),
            "X-Content-Type-Options: nosniff".to_string(),
            "X-Frame-Options: DENY".to_string(),
            "Referrer-Policy: no-referrer".to_string(),
            "Permissions-Policy: geolocation=(), camera=(), microphone=()".to_string(),
        ] {
            assert!(
                text.contains(&header),
                "缺少安全响应头 {header}；实际：\n{text}"
            );
        }
    }
}

/// 静态资源的缓存要分级：第三方 vendored 资源可缓存，我们自己的 app.js/app.css 不行。
///
/// 为什么必须分级：`write_response` 原来对**所有**响应写 `Cache-Control: no-store`，
/// 于是 174 KB 的 `codemirror.min.js` 每次刷新都要重下；而 `app.js`/`app.css` 随版本变，
/// 缓存一份旧的在学生机器上跑，会让「升级后行为不一致」这类问题极难排查。
#[test]
fn vendored_assets_are_cacheable_but_our_own_scripts_are_not() {
    let f = Fixture::new("cache-control");
    let headers_of = |path: &str| {
        let mut buf: Vec<u8> = Vec::new();
        write_response(&mut buf, f.route(&get(path, peer(1)))).expect("写响应");
        String::from_utf8_lossy(&buf).to_string()
    };

    let codemirror = headers_of("/assets/codemirror.js");
    assert!(
        codemirror.contains("Cache-Control: public, max-age=3600"),
        "第三方静态资源应允许缓存 1 小时：\n{codemirror}"
    );
    for path in ["/assets/app.js", "/assets/app.css", "/"] {
        let text = headers_of(path);
        assert!(
            text.contains("Cache-Control: no-store"),
            "{path} 必须 no-store（随版本变或承载会话）：\n{text}"
        );
    }
}

/// 真走 `handle()` 的 TLS 链路：握手 → 取首页 → 200 且带 CSP。
///
/// 之前只有 `serve()` 的用例，`ServerConnection::new` + `StreamOwned` 这段生产代码
/// 实际没被覆盖。
#[test]
fn tls_handle_serves_page_with_security_headers() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    use rustls::pki_types::ServerName;

    let mut f = Fixture::new("tls-handle");
    let tls_fixture = test_tls("handle");
    f.set_tls(Arc::clone(&tls_fixture.config));
    let app = Arc::clone(&f.app);

    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        handle(app, stream)
    });

    let client_config = trusting_client_config(&tls_fixture.cert_path);
    let server_name = ServerName::try_from("127.0.0.1").expect("服务器名");
    let conn = rustls::ClientConnection::new(Arc::new(client_config), server_name)
        .expect("客户端 TLS 会话");
    let tcp = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    tcp.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("设超时");
    let mut tls = rustls::StreamOwned::new(conn, tcp);

    tls.write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .expect("写请求");
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tls.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let result = server.join().expect("服务端线程");
    assert!(result.is_ok(), "handle() 应成功：{result:?}");

    let text = String::from_utf8_lossy(&response).to_string();
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "首页应 200：{}",
        &text[..text.len().min(120)]
    );
    assert!(text.contains("Content-Security-Policy:"), "首页必须带 CSP");
    assert!(text.contains("frame-ancestors 'none'"), "必须禁止被 iframe");
    assert!(
        text.contains("保密考试系统"),
        "返回的应是考试页面而不是错误页"
    );
}

/// 用明文（http://）访问 TLS 端口：握手失败必须被当成「普通失败连接」关闭。
///
/// 旧的懒握手实现会让错误从 `serve` 冒出来；v1.13.6 起显式握手 + 绝对截止，
/// 失败统一在 `handle_with_deadline` 里记录并关闭（返回 Ok，不 panic、不挂住）。
#[test]
fn plaintext_on_tls_port_is_rejected_without_panic() {
    use std::io::Write as _;
    use std::net::{TcpListener, TcpStream};

    let mut f = Fixture::new("tls-plain");
    let tls_fixture = test_tls("plain");
    f.set_tls(Arc::clone(&tls_fixture.config));
    let app = Arc::clone(&f.app);

    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        handle(app, stream)
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: t\r\n\r\n")
        .expect("写明文请求");
    client
        .shutdown(std::net::Shutdown::Write)
        .expect("半关闭写端");
    let result = server.join().expect("服务端线程");
    assert!(
        result.is_ok(),
        "握手失败应按普通失败关闭（不能 panic / 上报错给调用方）：{result:?}"
    );
    assert!(
        f.app.tls_handshake_timeouts.load(Ordering::SeqCst) >= 1,
        "握手失败必须计入诊断计数"
    );
}

/// `/api/time` 必须报告 `submitted`：前端靠它发现「服务端已经自动收卷」。
///
/// 注意：学生**主动交卷**会随交卷使会话失效（401，见 P3-02），所以这里验证的是
/// 前端真正依赖的路径——**监考强制收卷**（不置 sealed）后 `/api/time` 必须仍可用并
/// 报告 submitted=true；主动交卷那条单独断言 401 + 过期 cookie。
#[test]
fn time_info_reports_submitted() {
    let f = Fixture::new("time-submitted");
    let token = f.login_ok(STUDENT);
    let before = f.route(&get_csrf("/api/time", peer(1)).token(&token));
    assert_status(&before, 200, "取时应成功");
    assert_eq!(body_json(&before)["submitted"], false);

    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    // 监考强制收卷：学生会话仍在（学生端要靠这个接口发现「已被收卷」）。
    let collected = f.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&collected, 200, "监考收卷应成功");

    let after = f.route(&get_csrf("/api/time", peer(1)).token(&token));
    assert_status(&after, 200, "监考收卷后取时仍应成功");
    assert_eq!(
        body_json(&after)["submitted"],
        true,
        "必须报告已交卷，前端才能切到已交卷页"
    );
}

/// 学生主动交卷（默认策略）：会话立即失效，`/api/time` 与 `/api/paper` 都 401。
#[test]
fn voluntary_submit_revokes_session() {
    let f = Fixture::new("submit-revokes");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    for path in ["/api/time", "/api/paper"] {
        let resp = f.route(&get_csrf(path, peer(1)).token(&token));
        assert_status(&resp, 401, &format!("{path} 在交卷后必须 401"));
        assert!(
            set_cookie(&resp).contains("Max-Age=0"),
            "{path} 必须回过期 cookie：{}",
            set_cookie(&resp)
        );
    }
}

/// 首页提示随模式变化：TLS 说自签，明文说「仅限排障」。
#[test]
fn index_hint_matches_tls_mode() {
    let mut f = Fixture::new("index-hint");
    assert!(
        index_html(&f.app).contains("明文 HTTP"),
        "明文模式必须有醒目提示"
    );
    let tls_fixture = test_tls("hint");
    f.set_tls(Arc::clone(&tls_fixture.config));
    let html = index_html(&f.app);
    assert!(
        html.contains("自签证书"),
        "TLS 模式应提示自签与「继续前往」"
    );
    assert!(!html.contains("明文 HTTP"), "TLS 模式不应再说明文");
}

// ---------------------------------------------------------------------------
// 14. v1.5.2：SAN 跟随 --bind、IPv6 URL、状态短语
// ---------------------------------------------------------------------------

/// `--bind` 指向具体地址时，该地址必须进 SAN。
///
/// 多网卡教师机「只绑机房侧网卡」是 v1.4.7 起的推荐用法；SAN 里没有它，
/// 学生就会看到「名称不匹配」——比自签本身更吓人。
#[test]
fn tls_hosts_include_the_bound_address() {
    let no_candidates: Vec<std::net::Ipv4Addr> = Vec::new();
    let cli = Cli::parse_from(["exam-server", "--bind", "192.168.1.5"]);
    let hosts = tls_hosts(&cli, &no_candidates, "192.168.1.5");
    assert!(
        hosts.iter().any(|h| h == "192.168.1.5"),
        "绑定的地址必须进 SAN：{hosts:?}"
    );

    // 绑 0.0.0.0（默认）时不把通配地址写进 SAN——那不是学生访问的地址。
    let cli = Cli::parse_from(["exam-server"]);
    let hosts = tls_hosts(&cli, &no_candidates, "127.0.0.1");
    assert!(!hosts.iter().any(|h| h == "0.0.0.0"), "实际：{hosts:?}");
    assert!(hosts.iter().any(|h| h == "127.0.0.1"));
}

/// IPv6 字面量在 URL 里必须加方括号，否则不是合法 URL。
#[test]
fn url_host_brackets_ipv6_literals() {
    assert_eq!(url_host("::1"), "[::1]");
    assert_eq!(url_host("0:0:0:0:0:0:0:1"), "[0:0:0:0:0:0:0:1]");
    assert_eq!(url_host("192.168.1.5"), "192.168.1.5");
    assert_eq!(url_host("localhost"), "localhost");
    assert_eq!(url_host("[::1]"), "[::1]", "已经带方括号就不要重复加");
}

/// 403/405 必须写对理由短语（曾落到 `_ => "OK"`，日志里是 `403 OK`）。
#[test]
fn status_text_covers_403_and_405() {
    assert_eq!(status_text(403), "Forbidden");
    assert_eq!(status_text(405), "Method Not Allowed");
    assert_eq!(status_text(302), "Found");
}

/// 301 也要带 nosniff（其余安全头对无 body 的跳转没有意义）。
#[test]
fn redirect_301_carries_nosniff() {
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};

    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        handle_redirect_stream(
            &mut stream,
            "::1",
            8443,
            &["::1".to_string(), "127.0.0.1".to_string()],
        );
    });

    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    client
        .write_all(b"GET /x?y=1 HTTP/1.1\r\nHost: t\r\n\r\n")
        .expect("写请求");
    let mut buf = [0u8; 512];
    let n = client.read(&mut buf).expect("读响应");
    server.join().expect("线程");
    let text = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(text.starts_with("HTTP/1.1 301"), "{text}");
    assert!(text.contains("X-Content-Type-Options: nosniff"), "{text}");
    assert!(
        text.contains("Location: https://[::1]:8443/x?y=1"),
        "IPv6 必须加方括号且保留路径：{text}"
    );
}

/// 网页端代码题的编辑器必须在 textarea 挂到 DOM **之后**初始化。
///
/// v1.4.11 把 `CodeMirror.fromTextArea` 挪进了 `renderText()`（那时 textarea 还没挂载），
/// CodeMirror 内部要 `parentNode.insertBefore`，直接抛 TypeError → 含代码题的整页渲染中断。
/// demo 题库没有代码题、冒烟与演练也不覆盖，这个 bug 活了四个版本（v1.4.11–v1.5.1）。
/// 这里用源码顺序断言守住它，避免同类别再犯（前端没有跑单测的运行时）。
#[test]
fn code_editor_is_initialised_only_after_the_textarea_is_in_the_dom() {
    let js = include_str!("../assets/app.js");
    let render_text = js
        .split("function renderText")
        .nth(1)
        .expect("app.js 里应有 renderText")
        .split("\nfunction ")
        .next()
        .expect("截取 renderText 函数体");
    assert!(
        !render_text.contains("CodeMirror.fromTextArea"),
        "renderText 里不能直接初始化 CodeMirror：那时 textarea 还不一定在 DOM 里"
    );
    let append = js
        .find("q.appendChild(widget)")
        .expect("render() 必须先把控件（含 textarea）挂到 DOM");
    let ta_from_widget = js
        .find("const ta = widget.querySelector('textarea')")
        .expect("结构化控件包装后，仍要取出真正的 textarea");
    let init = js
        .find("initCodeEditor(ta, item)")
        .expect("render() 必须在挂载后初始化编辑器");
    assert!(
        append < ta_from_widget && ta_from_widget < init,
        "必须先 appendChild(widget) 再取 textarea 并 initCodeEditor(ta, item)"
    );
}

/// 重复的 `--tls-host` 要去重：否则同一个地址会报两条一模一样的自检警告。
#[test]
fn tls_hosts_are_deduplicated_after_normalisation() {
    let cli = Cli::parse_from([
        "exam-server",
        "--tls-host",
        "LOCALHOST",
        "--tls-host",
        "localhost",
    ]);
    let no_candidates: Vec<std::net::Ipv4Addr> = Vec::new();
    let hosts = tls_hosts(&cli, &no_candidates, "127.0.0.1");
    let count = hosts
        .iter()
        .filter(|h| h.eq_ignore_ascii_case("localhost"))
        .count();
    assert_eq!(count, 1, "重复地址只该出现一次：{hosts:?}");
}

/// 后台 sweep 的抢占窗口（`submitted=true` 但 `exported` 还没有）里交卷必须回 503。
///
/// 以前这里返回 `200 {"already":true,"file":null}`：前端会显示「已交卷」，而那一刻
/// 答题卡还没落盘；若 sweep 随后失败还会回滚状态，监考看到的和学生对不上。
#[test]
fn submit_during_sweep_returns_503() {
    let fx = Fixture::new("sweep-503");
    let token = fx.login_ok(2021001);
    {
        let mut state = fx.app.lock_state();
        let st = state.students.get_mut(&token).expect("学生状态应存在");
        st.submitted = true;
        st.exported = None;
    }
    let resp = fx.route(
        &post_json("/api/submit", json!({}), peer(1))
            .token(&token)
            .csrf(),
    );
    assert_status(&resp, 503, "sweep 窗口内交卷应返回 503");
    assert!(
        body_json(&resp)["error"]
            .as_str()
            .unwrap_or_default()
            .contains("封存"),
        "文案要说明正在封存"
    );
}

// ---------------------------------------------------------------------------
// 监考页（`/monitor`）
// ---------------------------------------------------------------------------
//
// 这一组用例盯的是「监考最怕的三件事」：
// 1) 令牌能从学生侧被绕过（学生 cookie 不该能读监考数据）；
// 2) 收卷/终止把数据弄坏（必须复用 `seal_and_export`，产生的卡要能被 `answer_sheet::open` 读）；
// 3) 误点「终止」把学生永久锁在门外（必须能解除，且答案不丢）。

/// 无令牌 / 错令牌一律 401，不区分「没带」与「带错」。
#[test]
fn monitor_stats_requires_the_token() {
    let fx = Fixture::new("monitor-auth");
    let no_token = fx.route(&get("/api/monitor/stats", peer(1)));
    assert_status(&no_token, 401, "没带令牌应 401");

    let mut wrong = get("/api/monitor/stats", peer(1));
    wrong
        .headers
        .insert("x-monitor-token".into(), "b".repeat(64));
    assert_status(&fx.route(&wrong), 401, "令牌不对应 401");
}

/// 学生 cookie **不能**读监考数据：这是越权边界，必须有回归用例。
#[test]
fn monitor_stats_rejects_student_cookie() {
    let fx = Fixture::new("monitor-cookie");
    let token = fx.login_ok(STUDENT);
    let resp = fx.route(&get("/api/monitor/stats", peer(1)).token(&token));
    assert_status(&resp, 401, "学生 cookie 不能当监考令牌");
}

/// 名单里的人没登录也要列出来（监考最关心「谁还没进来」），并按学号升序。
#[test]
fn monitor_stats_lists_roster_and_states() {
    let mut fx = Fixture::new("monitor-roster");
    fx.set_roster(&[STUDENT, 2021002]);
    let token = fx.login_ok(STUDENT);
    let qid = fx.qids(&token)[0].clone();
    assert_status(&fx.save(&token, &qid, "答案"), 200, "保存应成功");

    let stats = fx.monitor_stats();
    assert_eq!(stats["counts"]["roster"], 2, "名单 2 人");
    assert_eq!(stats["counts"]["logged_in"], 1, "只登录了 1 人");
    assert_eq!(stats["counts"]["not_logged_in"], 1, "还有 1 人没登录");
    assert_eq!(stats["counts"]["online"], 1, "刚保存过，应算在线");

    let rows = stats["students"].as_array().expect("students 应是数组");
    assert_eq!(rows.len(), 2, "名单里的两人都要有行");
    assert_eq!(rows[0]["id"], STUDENT, "按学号升序，2021001 在前");
    assert_eq!(rows[0]["state"], "answering");
    assert_eq!(rows[0]["answered"], 1, "已答 1 题");
    assert!(rows[0]["total"].as_u64().unwrap_or(0) >= 3, "总题数应 >= 3");
    assert_eq!(rows[1]["id"], 2021002);
    assert_eq!(rows[1]["state"], "not_logged_in");
}

/// 「封存中」与「已交卷」必须是两个状态：前者意味着卡还没落盘，监考不能当成已完成。
#[test]
fn monitor_stats_distinguishes_sealing_from_submitted() {
    let fx = Fixture::new("monitor-sealing");
    let token = fx.login_ok(STUDENT);
    // 直接摆出 sweep 的中间态：submitted=true 但 exported=None。
    {
        let mut state = fx.app.lock_state();
        let st = state.students.get_mut(&token).expect("学生状态应存在");
        st.submitted = true;
        st.exported = None;
    }
    let stats = fx.monitor_stats();
    assert_eq!(stats["counts"]["sealing"], 1, "应识别出 1 个封存中");
    assert_eq!(stats["counts"]["submitted"], 1, "也算已交卷");
    assert_eq!(stats["counts"]["exported"], 0, "但还没有卡");
    assert_eq!(stats["students"][0]["state"], "sealing");

    // 撤回「封存中」这个人为状态，才轮到学生自己交卷（否则 submit 按设计返回 503）。
    {
        let mut state = fx.app.lock_state();
        let st = state.students.get_mut(&token).expect("学生状态应存在");
        st.submitted = false;
    }
    assert_status(&fx.submit(&token), 200, "真正交卷应成功");
    let stats = fx.monitor_stats();
    assert_eq!(stats["counts"]["sealing"], 0);
    assert_eq!(stats["counts"]["exported"], 1);
    assert_eq!(stats["students"][0]["state"], "submitted");
    assert!(
        stats["students"][0]["submitted_at"].as_u64().unwrap_or(0) > 0,
        "已封存应有封存时刻"
    );
}

/// 统计接口**只给计数**：绝不能把答案带出来（否则监考页变成泄题面）。
#[test]
fn monitor_stats_never_leaks_answers() {
    let fx = Fixture::new("monitor-noleak");
    let token = fx.login_ok(STUDENT);
    let qid = fx.qids(&token)[0].clone();
    let secret = "这是学生的私密作答-donotleak";
    assert_status(&fx.save(&token, &qid, secret), 200, "保存应成功");

    let resp = fx.monitor_get("/api/monitor/stats");
    let body = String::from_utf8_lossy(&resp.body).to_string();
    assert!(!body.contains(secret), "监考统计里出现了答案内容：{body}");
    assert!(!body.contains(&qid), "连题号都不该下发");
}

/// 监考页与它的两个静态资源都要能取到，且**不缓存**（脚本随版本变）。
#[test]
fn monitor_page_and_assets_are_no_store() {
    let fx = Fixture::new("monitor-page");
    let page = fx.route(&get("/monitor", peer(1)));
    assert_status(&page, 200, "监考页应可访问");
    assert_eq!(page.cache_control, "no-store", "页面不能缓存");
    assert!(!page.body.is_empty(), "页面不应为空");

    for path in ["/assets/monitor.js", "/assets/monitor.css"] {
        let resp = fx.route(&get(path, peer(1)));
        assert_status(&resp, 200, "静态资源应可访问");
        assert_eq!(resp.cache_control, "no-store", "{path} 不能缓存");
    }

    // 安全响应头走 `write_response` 统一出口：这里顺带确认 CSP 也在页面上。
    let mut buf: Vec<u8> = Vec::new();
    write_response(&mut buf, page).expect("写响应");
    let text = String::from_utf8_lossy(&buf).to_string();
    assert!(text.contains("Content-Security-Policy:"), "缺 CSP");
    assert!(text.contains("Cache-Control: no-store"), "缺 no-store");
}

/// 令牌文件：首次生成、之后复用、内容是 64 位 hex、（Unix）权限 0600。
#[test]
fn monitor_token_file_is_generated_and_reused() {
    let dir = test_dir("monitor-token");
    std::fs::create_dir_all(&dir).expect("建目录");
    let first = monitor::load_or_generate_token(&dir, None, false).expect("生成令牌");
    let second = monitor::load_or_generate_token(&dir, None, false).expect("复用令牌");
    assert_eq!(first, second, "重启后应复用同一个令牌（书签才有效）");
    assert_eq!(first.len(), 64, "令牌应是 32 字节 hex");
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
    let path = monitor::token_path(&dir);
    assert!(path.is_file(), "令牌文件应落盘");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("读元数据")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "令牌文件应仅当前用户可读");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--monitor-token` 覆盖优先；比较必须是精确匹配（前缀不算）。
#[test]
fn monitor_token_override_and_exact_match() {
    let dir = test_dir("monitor-override");
    std::fs::create_dir_all(&dir).expect("建目录");
    let custom = "f".repeat(64);
    assert_eq!(
        monitor::load_or_generate_token(&dir, Some(&custom), false).expect("命令行覆盖"),
        custom,
        "命令行覆盖应优先"
    );
    assert!(monitor::token_matches(&custom, &custom));
    assert!(
        !monitor::token_matches(&custom, &custom[..32]),
        "前缀不能通过"
    );
    assert!(!monitor::token_matches(&custom, &"e".repeat(64)));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 「登录时间」只记首次：重登（断线重连）不刷新，否则监考页的时间会一直往后跳。
#[test]
fn monitor_logged_in_at_keeps_first_login() {
    let fx = Fixture::new("monitor-login-time");
    let _first = fx.login_ok(STUDENT);
    let at1 = fx.monitor_stats()["students"][0]["logged_in_at"]
        .as_u64()
        .expect("应有登录时间");
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let _second = fx.login_ok(STUDENT);
    let at2 = fx.monitor_stats()["students"][0]["logged_in_at"]
        .as_u64()
        .expect("应有登录时间");
    assert_eq!(at1, at2, "重登不应刷新首次登录时间");
}

/// 强制收卷：生成的卡必须能被 `answer_sheet::open` 读出（与学生交卷同一路径）。
#[test]
fn monitor_collect_seals_a_valid_sheet() {
    let fx = Fixture::new("monitor-collect");
    let token = fx.login_ok(STUDENT);
    let qids = fx.qids(&token);
    assert_status(
        &fx.save(&token, &qids[0], "监考收卷前的答案"),
        200,
        "保存应成功",
    );

    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 200, "收卷应成功");
    let name = body_json(&resp)["file"]
        .as_str()
        .unwrap_or_else(|| panic!("响应里应有 file"))
        .to_string();
    let path = fx.app.answers_dir.join(&name);
    let bytes = std::fs::read(&path).expect("答题卡应落盘");
    let sheet = answer_sheet::open(&fx.app.k_manifest, &bytes).expect("答题卡应可校验");
    assert_eq!(sheet.student_id, STUDENT);
    // 第 1 题是填空：服务端存的是 `encode_parts` 的 JSON 数组，不能直接与原文比较。
    let in_sheet = sheet.answers.iter().flatten().any(|raw| {
        answer_sheet::decode_parts(raw)
            .iter()
            .any(|part| part == "监考收卷前的答案")
    });
    assert!(in_sheet, "已保存的答案应进卡：{:?}", sheet.answers);

    // 学生侧立刻表现为「已交卷」。
    let paper = fx.route(&get_csrf("/api/paper", peer(1)).token(&token));
    assert_status(&paper, 200, "取卷仍应成功");
    assert_eq!(json_body(&paper)["submitted"], true);

    let events = fx.events();
    assert!(
        events
            .iter()
            .any(|e| e["ev"] == "monitor_collect" && e["student"] == STUDENT),
        "应有收卷审计行：{events:?}"
    );
}

/// 重复收卷是幂等的（返回 already，不再写盘）。
#[test]
fn monitor_collect_is_idempotent() {
    let fx = Fixture::new("monitor-collect-twice");
    let _token = fx.login_ok(STUDENT);
    let first = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&first, 200, "首次收卷应成功");
    let second = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&second, 200, "重复收卷也应成功");
    assert_eq!(json_body(&second)["already"], true, "第二次应标记 already");
    assert_eq!(fx.eea_files().len(), 1, "不应写出两份卡");
}

/// 批量收卷：服务端必须校验确认串（前端输入框挡不住 curl）。
#[test]
fn monitor_collect_all_requires_confirm_word() {
    let fx = Fixture::new("monitor-collect-all-confirm");
    let _token = fx.login_ok(STUDENT);

    let missing = fx.monitor_post("/api/monitor/collect-all", json!({}));
    assert_status(&missing, 400, "没有确认串应 400");
    let wrong = fx.monitor_post("/api/monitor/collect-all", json!({"confirm": "ok"}));
    assert_status(&wrong, 400, "确认串不对应 400");

    let ok = fx.monitor_post("/api/monitor/collect-all", json!({"confirm": "收卷"}));
    assert_status(&ok, 200, "确认串正确应成功");
    let body = body_json(&ok);
    assert_eq!(body["collected"].as_array().map(Vec::len), Some(1));
    assert_eq!(fx.eea_files().len(), 1, "应写出 1 份卡");
}

/// 批量收卷里「某人正被封存」只算那一人失败，不影响其他人。
#[test]
fn monitor_collect_all_reports_partial_failure() {
    let mut fx = Fixture::new("monitor-collect-all-partial");
    let token_a = fx.login_ok(STUDENT);
    // ① 把第一位摆成「封存中」（sweep 的中间态）：collect_one 会判失败，但不能影响别人。
    {
        let mut state = fx.app.lock_state();
        let st = state.students.get_mut(&token_a).expect("学生状态应存在");
        st.submitted = true;
        st.exported = None;
    }
    // ② 第二位直接插进状态表：再走一次登录会把第一位顶掉（同学号单会话），
    //    这里只需要一个「未封存」的会话存在即可。
    fx.insert_fake_student("fake-token-2021002", 2021002);
    let _ = &mut fx;
    let resp = fx.monitor_post("/api/monitor/collect-all", json!({"confirm": "收卷"}));
    assert_status(&resp, 200, "批量收卷整体应成功");
    let body = body_json(&resp);
    assert_eq!(
        body["failed"].as_array().map(Vec::len),
        Some(1),
        "封存中的那位应单独失败：{body}"
    );
    assert_eq!(
        body["collected"].as_array().map(Vec::len),
        Some(1),
        "另一位应被收卷：{body}"
    );
    assert_eq!(fx.eea_files().len(), 1, "只写出成功那位的卡");
}

/// 终止 = 先封存 → 再吊销 token → 再封禁；解除后能重新登录且答案还在。
#[test]
fn monitor_block_seals_revokes_and_can_be_undone() {
    let fx = Fixture::new("monitor-block");
    let token = fx.login_ok(STUDENT);
    let qids = fx.qids(&token);
    assert_status(
        &fx.save(&token, &qids[0], "终止前的答案"),
        200,
        "保存应成功",
    );

    let resp = fx.monitor_post(
        "/api/monitor/block",
        json!({"student_id": STUDENT, "reason": "违纪"}),
    );
    assert_status(&resp, 200, "终止应成功");
    assert!(
        body_json(&resp)["sealed"].as_str().is_some(),
        "终止前必须封存答题卡"
    );
    assert_eq!(fx.eea_files().len(), 1, "应有答题卡落盘");

    // ② token 已吊销
    let after = fx.route(&get("/api/paper", peer(1)).token(&token));
    assert_status(&after, 401, "被终止后旧 token 应立即失效");

    // ③ 重新登录被拒
    let relogin = fx.login(STUDENT);
    assert_status(&relogin, 403, "被终止的学生不能重新登录");
    assert!(
        err_msg(&relogin).contains("监考"),
        "文案要说清是监考终止的：{}",
        err_msg(&relogin)
    );

    // 解除后能登录，且答案仍在（封存的卡与状态文件都没被删）
    let unblock = fx.monitor_post("/api/monitor/unblock", json!({"student_id": STUDENT}));
    assert_status(&unblock, 200, "解除应成功");
    let token2 = fx.login_ok(STUDENT);
    // 终止时卡已封存：重登后按默认策略（仅教师可看原卷）不再下发卷面，
    // 所以「答案还在」要对着答题卡验证，而不是对着 /api/paper。
    let paper = fx.paper_json(&token2);
    assert_eq!(paper["submitted"], true, "解除后仍是已交卷：{paper}");
    let sheet_path = fx.eea_files();
    assert_eq!(sheet_path.len(), 1, "答题卡应仍在");
    let bytes = std::fs::read(&sheet_path[0]).expect("读答题卡");
    let sheet = answer_sheet::open(&fx.app.k_manifest, &bytes).expect("答题卡应仍可校验");
    let kept = sheet.answers.iter().flatten().any(|raw| {
        answer_sheet::decode_parts(raw)
            .iter()
            .any(|part| part == "终止前的答案")
    });
    assert!(kept, "解除后答题卡里的答案应还在：{:?}", sheet.answers);

    let events = fx.events();
    assert!(
        events.iter().any(|e| e["ev"] == "monitor_block"),
        "应有终止审计行"
    );
    assert!(
        events.iter().any(|e| e["ev"] == "monitor_unblock"),
        "应有解除审计行"
    );
}

/// 写操作要求 CSRF 头（与学生接口同口径）。
#[test]
fn monitor_write_requires_csrf_header() {
    let fx = Fixture::new("monitor-csrf");
    let _token = fx.login_ok(STUDENT);
    let mut req = post_json(
        "/api/monitor/collect",
        json!({"student_id": STUDENT}),
        peer(1),
    );
    req.headers
        .insert("x-monitor-token".into(), fx.app.monitor_token.clone());
    let resp = fx.route(&req);
    assert_status(&resp, 403, "缺 CSRF 头应 403");
    assert!(err_msg(&resp).contains("CSRF"), "文案应点名 CSRF");
}

/// 默认 `allow`：明文模式下也能收卷（产品决定：机房可能只跑明文排障）。
#[test]
fn monitor_write_allowed_in_plaintext_by_default() {
    let fx = Fixture::new("monitor-plaintext-allow");
    let _token = fx.login_ok(STUDENT);
    assert!(!fx.app.secure_cookies, "fixture 是明文模式");
    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 200, "默认 allow：明文下也应允许收卷");
}

/// `tls-only`：明文下写操作 403，但只读仍可用。
#[test]
fn monitor_tls_only_blocks_writes_in_plaintext() {
    let mut fx = Fixture::new("monitor-tls-only");
    let _token = fx.login_ok(STUDENT);
    fx.set_monitor_write_mode(monitor::MonitorWriteMode::TlsOnly);

    let stats = fx.monitor_get("/api/monitor/stats");
    assert_status(&stats, 200, "只读不受影响");
    assert_eq!(json_body(&stats)["write_mode"], "tls-only");
    assert_eq!(json_body(&stats)["plaintext_warning"], true);

    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 403, "明文 + tls-only 应拒绝写操作");
    assert!(
        err_msg(&resp).contains("write-mode"),
        "文案要告诉老师怎么开：{}",
        err_msg(&resp)
    );
}

/// 审计行只记令牌**指纹**，绝不能把令牌本身写进日志。
#[test]
fn monitor_audit_never_contains_the_token() {
    let fx = Fixture::new("monitor-audit");
    let _token = fx.login_ok(STUDENT);
    assert_status(
        &fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT})),
        200,
        "收卷应成功",
    );
    let text =
        std::fs::read_to_string(fx.app.answers_dir.join("events.jsonl")).expect("事件日志应存在");
    assert!(
        !text.contains(&fx.app.monitor_token),
        "审计日志里出现了令牌明文：{text}"
    );
    let events = fx.events();
    let line = events
        .iter()
        .find(|e| e["ev"] == "monitor_collect")
        .expect("应有收卷审计行");
    let by = line["by"].as_str().expect("应有 by 字段");
    assert_eq!(by.len(), 8, "指纹应是 8 位 hex：{by}");
}

/// 未登录的学号去收卷 → 404（不是 500：这不是服务端错误）。
#[test]
fn monitor_collect_unknown_student_is_404() {
    let fx = Fixture::new("monitor-collect-unknown");
    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": 999999}));
    assert_status(&resp, 404, "没有会话的学号应 404");
}

// ---------------------------------------------------------------- 监考页：安全面补充
// 这五条是 v1.8.0 复审发现的门禁缺口：越权只测了「读」、没测「写」；GET 调写；弱令牌；
// 令牌是否漏进响应体；收卷与学生交卷撞车时的语义。

/// 学生 cookie 不能调**写**接口（v1.8.0 只测了读接口，写接口漏了越权用例）。
#[test]
fn monitor_write_rejects_student_cookie() {
    let fx = Fixture::new("monitor-write-needs-token");
    let token = fx.login_ok(STUDENT);
    let mut req = post_json(
        "/api/monitor/collect",
        json!({"student_id": STUDENT}),
        peer(1),
    )
    .csrf();
    req.headers
        .insert("cookie".into(), format!("ees_token={token}"));
    assert_status(&fx.route(&req), 401, "学生 cookie 不能替学生收卷");
}

/// 写接口只认 POST：GET 落到 404（不存在的路由），不能被「顺手 GET 一下」触发。
#[test]
fn monitor_write_route_rejects_get() {
    let fx = Fixture::new("monitor-write-get-404");
    assert_status(
        &fx.monitor_get("/api/monitor/collect"),
        404,
        "GET 写接口应当不存在",
    );
    assert_status(
        &fx.monitor_get("/api/monitor/collect-all"),
        404,
        "GET 批量接口应当不存在",
    );
}

/// 弱令牌必须拒绝：`--monitor-token abc` 这种在局域网里 1 秒就能枚举出来。
#[test]
fn weak_monitor_token_is_rejected_unless_allowed() {
    let dir = test_dir("monitor-weak-token");
    let err =
        monitor::load_or_generate_token(&dir, Some("abc"), false).expect_err("弱令牌应被拒绝");
    assert!(
        format!("{err}").contains("monitor-token"),
        "错误文案要点名参数：{err}"
    );
    // 逃生阀：显式允许时照用（横幅会红字警告）。
    let allowed = monitor::load_or_generate_token(&dir, Some("abc"), true).expect("显式允许");
    assert_eq!(allowed, "abc");
    let _ = dir;
}

/// 令牌本身不能出现在任何响应体里（只在启动横幅与令牌文件里）。
#[test]
fn monitor_token_never_appears_in_responses() {
    let fx = Fixture::new("monitor-token-not-leaked");
    let _token = fx.login_ok(STUDENT);
    let token = fx.app.monitor_token.clone();
    for resp in [
        fx.monitor_get("/api/monitor/stats"),
        fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT})),
        fx.monitor_get("/monitor"),
    ] {
        let body = String::from_utf8_lossy(&resp.body).to_string();
        assert!(!body.contains(&token), "响应体里出现了监考令牌明文");
    }
}

/// 收卷与学生交卷撞车：两种顺序都只产生**一份**答题卡，后来的一方拿到 `already`。
#[test]
fn monitor_collect_and_student_submit_do_not_double_write() {
    // 顺序 A：学生先交卷，监考再点收卷 → 监考拿到 already，不重复写盘。
    let fx = Fixture::new("monitor-vs-submit-student-first");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.submit(&token), 200, "学生交卷应成功");
    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 200, "已封存时监考收卷应为 200");
    let body = String::from_utf8_lossy(&resp.body).to_string();
    assert!(body.contains("already"), "应回报 already：{body}");
    assert_eq!(eea_count(&fx.app.answers_dir), 1, "只应有一份答题卡");

    // 顺序 B：监考先收卷，学生再点交卷 → 学生拿到 already，同样只有一份。
    drop(fx);
    let fx = Fixture::new("monitor-vs-submit-monitor-first");
    let token = fx.login_ok(STUDENT);
    assert_status(
        &fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT})),
        200,
        "监考收卷应成功",
    );
    assert_status(&fx.submit(&token), 200, "之后学生交卷应返回已交卷（200）");
    assert_eq!(eea_count(&fx.app.answers_dir), 1, "只应有一份答题卡");
}

/// 答题卡目录里的 `.eea` 个数（撞车用例用它断言「只写一份」）。
fn eea_count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .expect("读答题卡目录")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".eea"))
        .count()
}

// ---------------------------------------------------------------------------
// 15. v1.11：地址通告 / 证书 SAN / 绑定错误 / 301 白名单（现场事故回归）
//
// 背景：隔离考场没有默认网关时，`local_ip()` 的 UDP 路由探测失败，旧实现静默回退
// 127.0.0.1，横幅/GUI/监考页/SAN 全部继承这个假地址，老师把它发给学生后全班连不上。
// 这一节的用例专门盯住「探测失败不许静默」「通告地址必须进 SAN」「多网卡全覆盖」
// 三件事——旧实现下它们全部是红的。
// ---------------------------------------------------------------------------

/// 探测失败时不得静默把 127.0.0.1 当学生地址：横幅必须给出告警与出路。
#[test]
fn banner_warns_when_lan_address_detection_fails() {
    let (host, failed) = advertise_host_with("0.0.0.0", None, None);
    assert_eq!(host, "127.0.0.1", "失败时只能退回回环，但必须报告失败");
    assert!(failed, "探测失败必须如实报告，不能假装成功");

    let lines = banner_lines(&BannerInfo {
        scheme: "https",
        port: 8443,
        advertise: &host,
        detect_failed: failed,
        bind: "0.0.0.0",
        candidates: &[],
    });
    assert_eq!(
        lines[0], "考试服务已启动：https://127.0.0.1:8443/",
        "第一行格式是管理端解析契约：{lines:?}"
    );
    let joined = lines.join("\n");
    assert!(joined.contains("未能自动探测局域网地址"), "{joined}");
    assert!(
        joined.contains("ipconfig") && joined.contains("--advertise-host"),
        "必须给出两条可执行的出路：{joined}"
    );
    assert!(
        joined.contains("不要发给学生"),
        "探测失败时 127.0.0.1 是假地址，必须明说别发给学生：{joined}"
    );
    assert!(joined.contains("防火墙"), "防火墙提示要在：{joined}");
}

/// 有候选地址时横幅列出「本机地址」，第一行用探测到的地址。
#[test]
fn banner_lists_local_candidates() {
    let ip = std::net::Ipv4Addr::new(10, 68, 129, 183);
    let (host, failed) = advertise_host_with("0.0.0.0", None, Some(ip));
    assert_eq!(host, "10.68.129.183");
    assert!(!failed, "探测成功时不应报告失败");

    let lines = banner_lines(&BannerInfo {
        scheme: "http",
        port: 8080,
        advertise: &host,
        detect_failed: failed,
        bind: "0.0.0.0",
        candidates: &[ip],
    });
    assert_eq!(lines[0], "考试服务已启动：http://10.68.129.183:8080/");
    assert!(
        lines.iter().any(|l| l == "本机地址：10.68.129.183"),
        "多网卡时要列出全部候选：{lines:?}"
    );
    assert!(
        !lines.join("\n").contains("未能自动探测"),
        "探测成功时不该出现失败告警：{lines:?}"
    );
}

/// `--advertise-host` 优先于自动探测，并进入证书 SAN。
#[test]
fn advertise_host_override_wins_and_enters_san() {
    let cli = Cli::parse_from(["exam-server", "--advertise-host", "10.9.8.7"]);
    let (host, failed) = advertise_host_with(&cli.bind, cli.advertise_host.as_deref(), None);
    assert_eq!(host, "10.9.8.7", "显式指定的地址优先");
    assert!(!failed, "显式指定了地址就不算探测失败");

    let no_candidates: Vec<std::net::Ipv4Addr> = Vec::new();
    let hosts = tls_hosts(&cli, &no_candidates, &host);
    assert!(
        hosts.iter().any(|h| h == "10.9.8.7"),
        "老师指定的地址必须在 SAN 里，否则学生照样报名称不匹配：{hosts:?}"
    );
}

/// 回环绑定必须有醒目告警（学生永远连不上，界面不能静默）。
#[test]
fn loopback_bind_is_flagged_in_the_banner() {
    assert!(is_loopback_bind("127.0.0.1"));
    assert!(is_loopback_bind("::1"));
    assert!(is_loopback_bind("[::1]"));
    assert!(is_loopback_bind("localhost"));
    assert!(!is_loopback_bind("0.0.0.0"));

    let lines = banner_lines(&BannerInfo {
        scheme: "https",
        port: 8443,
        advertise: "127.0.0.1",
        detect_failed: false,
        bind: "127.0.0.1",
        candidates: &[],
    });
    assert!(
        lines.join("\n").contains("仅本机可访问"),
        "绑回环必须告诉老师「学生连不上」：{lines:?}"
    );
}

/// `--bind ::` 在 Windows 上是 IPv6-only：横幅绝不能打印一个 IPv4 死地址。
#[test]
fn ipv6_wildcard_never_advertises_ipv4() {
    let detected = std::net::Ipv4Addr::new(192, 168, 1, 5);
    let (host, _) = advertise_host_with("::", None, Some(detected));
    assert_eq!(host, "::1", "IPv6 通配监听不能通告 IPv4 地址");

    let lines = banner_lines(&BannerInfo {
        scheme: "https",
        port: 8443,
        advertise: &host,
        detect_failed: false,
        bind: "::",
        candidates: &[detected],
    });
    let joined = lines.join("\n");
    assert!(joined.contains("https://[::1]:8443/"), "{joined}");
    assert!(joined.contains("只监听 IPv6"), "要说明 :: 的语义：{joined}");
    assert!(
        !joined.contains("192.168.1.5"),
        "IPv6 监听时横幅出现 IPv4 会把学生引向死地址：{joined}"
    );
}

/// 方括号 IPv6 归一化：`[::1]` 与 `::1` 等价，且以 IP 形式进 SAN（不是 DNS）。
#[test]
fn bracketed_ipv6_is_normalised_for_san() {
    assert_eq!(crate::tls::normalize_host("[::1]"), "::1");
    assert_eq!(crate::tls::normalize_host("[0:0:0:0:0:0:0:1]"), "::1");
    let cli = Cli::parse_from(["exam-server", "--tls-host", "[::1]", "--bind", "::1"]);
    let no_candidates: Vec<std::net::Ipv4Addr> = Vec::new();
    let hosts = tls_hosts(&cli, &no_candidates, "::1");
    assert!(hosts.iter().any(|h| h == "::1"), "{hosts:?}");
    assert!(
        !hosts.iter().any(|h| h.contains('[')),
        "SAN 里不能留方括号（那不是合法 IP，会被写成 DNS 名）：{hosts:?}"
    );
}

/// `--tls-host` 是**追加**：默认 SAN（候选 + 通告地址 + 回环）必须保留。
///
/// 旧语义是替换——老师写 `--tls-host 10.0.0.9` 本意在「多覆盖一个地址」，
/// 实际把横幅要用的地址从证书里删掉了，学生按横幅访问就报名称不匹配。
#[test]
fn tls_host_appends_instead_of_replacing() {
    let cli = Cli::parse_from(["exam-server", "--tls-host", "10.0.0.9"]);
    let candidates = vec![std::net::Ipv4Addr::new(172, 16, 23, 55)];
    let hosts = tls_hosts(&cli, &candidates, "172.16.23.55");
    for want in ["10.0.0.9", "172.16.23.55", "127.0.0.1", "localhost"] {
        assert!(
            hosts.iter().any(|h| h == want),
            "{want} 必须仍在 SAN 里（追加语义）：{hosts:?}"
        );
    }
    assert!(
        !hosts.iter().any(|h| h == "0.0.0.0"),
        "通配地址不是学生访问的地址，不能进 SAN：{hosts:?}"
    );
}

/// SAN 覆盖本机**全部**候选地址：多网卡时只覆盖一个，另一网段学生就报名称不匹配。
#[test]
fn san_covers_every_candidate_address() {
    let cli = Cli::parse_from(["exam-server"]);
    let candidates = vec![
        std::net::Ipv4Addr::new(172, 16, 23, 55),
        std::net::Ipv4Addr::new(10, 68, 129, 183),
        std::net::Ipv4Addr::new(192, 168, 213, 1),
    ];
    let hosts = tls_hosts(&cli, &candidates, "172.16.23.55");
    for ip in &candidates {
        assert!(
            hosts.iter().any(|h| h == &ip.to_string()),
            "{ip} 缺失会让该网段学生看到名称不匹配：{hosts:?}"
        );
    }
}

/// `--port 0` = 内核分配随机端口；横幅必须打印**实际**端口而不是 `:0`。
#[test]
fn port_zero_uses_the_ephemeral_bound_port() {
    // 0 是合法值（脚本/测试常用），但对外地址不能是 `:0`。
    assert!(
        Cli::try_parse_from(["exam-server", "--port", "0"]).is_ok(),
        "0 应被接受（随机端口）"
    );
    assert!(
        Cli::try_parse_from(["exam-server", "--port", "65536"]).is_err(),
        "上界之外应被拒绝"
    );

    let listener = bind_listener("127.0.0.1", 0).expect("绑定随机端口");
    let actual = bound_port(&listener, 0);
    assert_ne!(actual, 0, "必须用内核分配的实际端口，不能沿用请求值 0");
    assert_eq!(
        actual,
        listener.local_addr().expect("local_addr").port(),
        "应与真实监听端口一致"
    );
    // 请求了具体端口时原样返回（正常情况下二者相同）。
    let listener = bind_listener("127.0.0.1", 0).expect("绑定随机端口");
    let actual = bound_port(&listener, 0);
    assert_eq!(bound_port(&listener, actual), actual);
}

/// 绑定失败要按原因给不同修法：地址不属于本机 ≠ 端口被占用。
#[test]
fn bind_errors_are_classified_by_cause() {
    let in_use = std::io::Error::from_raw_os_error(10048);
    let not_available = std::io::Error::from_raw_os_error(10049);
    let a = describe_bind_error("0.0.0.0:8443", &in_use);
    let b = describe_bind_error("192.0.2.77:8443", &not_available);
    assert!(a.contains("占用"), "端口占用要说清：{a}");
    assert!(
        b.contains("不属于本机"),
        "「网卡上没有这个地址」不能报成端口占用（会把老师带偏）：{b}"
    );
    assert!(
        !b.contains("端口已被其他程序占用"),
        "两种原因不能混为一谈：{b}"
    );
}

/// 301 只沿用白名单里的 Host：多网卡时沿用学生实际访问的那块网卡，其它一律回退。
#[test]
fn redirect_only_trusts_whitelisted_hosts() {
    let allowed = redirect_allowed_hosts(
        "172.16.23.55",
        "0.0.0.0",
        &[std::net::Ipv4Addr::new(10, 68, 129, 183)],
    );
    // 白名单内：沿用学生实际到达的地址（否则会被 301 到另一个网段，反而更糟）。
    let loc = redirect_location(
        "/a?b=1",
        Some("10.68.129.183"),
        "172.16.23.55",
        &allowed,
        8443,
    );
    assert_eq!(loc, "https://10.68.129.183:8443/a?b=1");
    // 白名单外：回退启动地址，绝不照抄（防开放重定向）。
    let loc = redirect_location("/", Some("evil.example"), "172.16.23.55", &allowed, 8443);
    assert_eq!(loc, "https://172.16.23.55:8443/");
    // 白名单里的回环也一样允许（老师本机调试）。
    let loc = redirect_location("/", Some("127.0.0.1"), "172.16.23.55", &allowed, 8443);
    assert_eq!(loc, "https://127.0.0.1:8443/");
}

/// 从请求头取 Host：去端口、IPv6 保留方括号内的地址、缺失返回 None。
#[test]
fn http_host_header_is_parsed() {
    assert_eq!(
        http_host_header("GET / HTTP/1.1\r\nHost: 172.16.23.55:8080\r\n\r\n").as_deref(),
        Some("172.16.23.55")
    );
    assert_eq!(
        http_host_header("GET / HTTP/1.1\r\nHost: [::1]:8443\r\n\r\n").as_deref(),
        Some("::1")
    );
    assert_eq!(http_host_header("GET / HTTP/1.1\r\n\r\n"), None);
    assert_eq!(
        http_host_header("GET / HTTP/1.1\r\nhost:  LocalHost \r\n\r\n").as_deref(),
        Some("LocalHost"),
        "Host 头大小写不敏感"
    );
}

/// 监考页 stats 必须告诉前端「服务端到底允不允许写」。
///
/// v1.10.x：页面自己拿 `write_mode == "tls-only"` 当「禁写」，HTTPS 下也把按钮全禁，
/// 老师收不了卷、终止不了人（服务端其实允许）。
#[test]
fn monitor_stats_report_whether_writes_are_allowed() {
    let mut fx = Fixture::new("monitor-writes-allowed");
    let _ = fx.login_ok(STUDENT);

    let body = json_body(&fx.monitor_get("/api/monitor/stats"));
    assert_eq!(body["writes_allowed"], true, "默认 allow 下应允许写");
    assert!(
        body.get("rejected_conns").is_some(),
        "并发拒绝数要暴露出来，便于现场区分「上限撞了」与「网络问题」"
    );

    fx.set_monitor_write_mode(monitor::MonitorWriteMode::TlsOnly);
    let body = json_body(&fx.monitor_get("/api/monitor/stats"));
    assert_eq!(body["writes_allowed"], false, "明文 + tls-only 才是真禁写");
}

/// `--advertise-host` 必须是「校验过的输入」：带端口/路径/空白的值要拒绝，
/// IPv6 方括号要归一化——否则横幅会拼出非法 URL，现场表现是「服务起来了但点不开」。
#[test]
fn advertise_host_override_is_validated() {
    assert_eq!(
        validate_advertise_host("10.9.8.7").expect("IPv4 合法"),
        "10.9.8.7"
    );
    assert_eq!(
        validate_advertise_host("[::1]").expect("方括号 IPv6 合法"),
        "::1"
    );
    assert_eq!(
        validate_advertise_host("exam.school.local").expect("域名合法"),
        "exam.school.local"
    );
    for bad in ["host:8443", "https://x", "a/b", "evil example", ""] {
        assert!(
            validate_advertise_host(bad).is_err(),
            "非法值必须被拒绝：{bad:?}"
        );
    }
}

// ---------------------------------------------------------------- 网页端切屏上报 / 水印字段

/// 未登录、或 cookie 对应的会话已失效时，事件接口必须是 401（不能匿名刷计数）。
#[test]
fn web_event_requires_a_live_session() {
    let fx = Fixture::new("web-event-needs-session");
    // 完全不带 cookie。
    let anonymous =
        fx.route(&post_json("/api/monitor/event", json!({"kind": "blur"}), peer(1)).csrf());
    assert_status(&anonymous, 401, "未登录不能上报切屏");

    // 带一个不存在的 token。
    let bad = fx.route(
        &post_json("/api/monitor/event", json!({"kind": "blur"}), peer(1))
            .csrf()
            .token("deadbeef"),
    );
    assert_status(&bad, 401, "失效会话不能上报切屏");
}

/// 缺 CSRF 头必须 403：否则任意网页都能替学生刷切屏次数（把监考页数字搞乱）。
#[test]
fn web_event_requires_csrf_header() {
    let fx = Fixture::new("web-event-needs-csrf");
    let token = fx.login_ok(STUDENT);
    let resp =
        fx.route(&post_json("/api/monitor/event", json!({"kind": "blur"}), peer(1)).token(&token));
    assert_status(&resp, 403, "缺 CSRF 头应拒绝");
}

/// kind 只接受前端约定的四个值：拼错的值若被静默接受，切屏统计会变成「谁都能刷」。
#[test]
fn web_event_rejects_unknown_kind() {
    let fx = Fixture::new("web-event-bad-kind");
    let token = fx.login_ok(STUDENT);
    for bad in ["screenshot", "copy", "", "BLUR"] {
        let resp = fx.web_event(&token, bad);
        assert_status(&resp, 400, "未知事件类型应 400");
    }
    // 缺 kind 字段。
    let missing = fx.route(
        &post_json("/api/monitor/event", json!({}), peer(1))
            .csrf()
            .token(&token),
    );
    assert_status(&missing, 400, "缺 kind 应 400");
}

/// 只有「离开页面」（blur/hidden）计数；focus/visible 不增加；返回值与 stats 一致。
#[test]
fn web_event_counts_switches_into_stats() {
    let fx = Fixture::new("web-event-counts");
    let token = fx.login_ok(STUDENT);

    let first = fx.web_event(&token, "blur");
    assert_status(&first, 200, "首次上报应成功");
    assert_eq!(
        json_body(&first)["switches"].as_u64(),
        Some(1),
        "blur 应把切屏数加到 1"
    );

    // 同一秒内的 focus 不计数，但接口照常 200（前端用它确认链路正常）。
    let focus = fx.web_event(&token, "focus");
    assert_status(&focus, 200, "focus 应被接受");
    assert_eq!(json_body(&focus)["switches"].as_u64(), Some(1));

    // 清掉节流时间戳，模拟「过了一秒」再切一次。
    {
        let mut state = fx.app.state.lock().unwrap();
        let st = state.students.get_mut(&token).expect("会话应有效");
        st.last_switch_at = 0;
    }
    let second = fx.web_event(&token, "hidden");
    assert_eq!(
        json_body(&second)["switches"].as_u64(),
        Some(2),
        "hidden 也算一次切屏"
    );

    let stats = json_body(&fx.monitor_get("/api/monitor/stats"));
    let row = stats["students"]
        .as_array()
        .expect("students")
        .iter()
        .find(|row| row["id"].as_u64() == Some(STUDENT))
        .expect("名单里应有该学生");
    assert_eq!(row["switches"].as_u64(), Some(2), "stats 行应带切屏次数");
    assert_eq!(
        stats["counts"]["switches"].as_u64(),
        Some(2),
        "counts 应有切屏汇总"
    );
}

/// 1 秒节流：同一秒内的第二次切屏不增加（blur + visibilitychange 会成对触发）。
#[test]
fn web_event_throttles_within_one_second() {
    let fx = Fixture::new("web-event-throttle");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次成功");
    // 同一个秒内再来一次：服务端应保持 1。
    let again = fx.web_event(&token, "hidden");
    assert_eq!(
        json_body(&again)["switches"].as_u64(),
        Some(1),
        "1 秒内第二次不应累加"
    );
}

/// 单生上限：恶意/异常的连续上报不能把计数刷到天文数字。
#[test]
fn web_event_is_capped_per_student() {
    let fx = Fixture::new("web-event-cap");
    let token = fx.login_ok(STUDENT);
    {
        let mut state = fx.app.state.lock().unwrap();
        let st = state.students.get_mut(&token).expect("会话应有效");
        st.switches = SWITCH_EVENT_MAX;
        st.last_switch_at = 0;
    }
    let resp = fx.web_event(&token, "blur");
    assert_status(&resp, 200, "到上限也应正常返回");
    assert_eq!(
        json_body(&resp)["switches"].as_u64(),
        Some(u64::from(SWITCH_EVENT_MAX)),
        "不应超过上限"
    );
}

/// 重登不清零：切屏计数按 (学号, 场次) 累计在 `State` 上，退出后重登必须继承。
///
/// 为什么重要：v1.11 的计数放在 `Student` 上，退出→重登就新建一个 `Student`，
/// 数字归零——学生只要点一下「退出」再登录，就能把监考页的切屏次数刷掉。
#[test]
fn switch_count_survives_logout_and_relogin() {
    let fx = Fixture::new("switch-survives-relogin");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏应成功");
    fx.pass_switch_throttle(&token);
    assert_eq!(
        json_body(&fx.web_event(&token, "hidden"))["switches"].as_u64(),
        Some(2),
        "第二次切屏应累计到 2"
    );

    // 主动退出：会话与 Student 都会被删掉，计数只能留在 State 的累计表里。
    let out = fx.route(
        &post_json("/api/logout", json!({}), peer(1))
            .csrf()
            .token(&token),
    );
    assert_status(&out, 200, "退出应成功");
    assert_status(
        &fx.route(&get_csrf("/api/paper", peer(1)).token(&token)),
        401,
        "退出后旧 token 应失效",
    );

    // 重登：计数必须继承（否则退出→重登即可刷零）。
    let again = fx.login_ok(STUDENT);
    assert_eq!(fx.switches_of(&again), 2, "重登后切屏计数必须保留");
    fx.pass_switch_throttle(&again);
    assert_eq!(
        json_body(&fx.web_event(&again, "blur"))["switches"].as_u64(),
        Some(3),
        "重登后再切一次应为 3"
    );

    // 监考页行数据也必须显示累计值，而不是 0。
    let stats = fx.monitor_stats();
    let row = stats["students"]
        .as_array()
        .expect("students")
        .iter()
        .find(|row| row["id"].as_u64() == Some(STUDENT))
        .expect("表格里应有该学生");
    assert_eq!(row["switches"].as_u64(), Some(3), "监考页应看到累计 3 次");
}

/// 第二台设备登录：旧会话被顶掉，但累计计数保留（换设备不能成为刷零手段）。
#[test]
fn switch_count_survives_second_device_login() {
    let fx = Fixture::new("switch-second-device");
    let device_a = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&device_a, "blur"), 200, "A 设备切屏");
    fx.pass_switch_throttle(&device_a);
    assert_status(&fx.web_event(&device_a, "hidden"), 200, "A 设备再切一次");
    assert_eq!(fx.switches_of(&device_a), 2);

    // 同一学号在第二台设备登录：单会话语义下旧 token 必须失效。
    let device_b = fx.login_ok(STUDENT);
    assert_status(
        &fx.route(&get_csrf("/api/paper", peer(1)).token(&device_a)),
        401,
        "旧会话应被第二台设备顶掉",
    );
    assert_eq!(fx.switches_of(&device_b), 2, "第二台设备登录后累计保留");
    fx.pass_switch_throttle(&device_b);
    assert_eq!(
        json_body(&fx.web_event(&device_b, "blur"))["switches"].as_u64(),
        Some(3),
        "第二台设备继续累计"
    );
}

/// 被监考终止（会话被删 + 封禁）也不丢累计：解除封禁后重登，计数仍在。
///
/// 现场语义：监考「终止」是惩罚而不是清零手段；学生不能靠被终止再解除把数字洗掉。
#[test]
fn switch_count_survives_monitor_block_and_unblock() {
    let fx = Fixture::new("switch-block");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");
    fx.pass_switch_throttle(&token);
    assert_status(&fx.web_event(&token, "hidden"), 200, "第二次切屏");

    let block = fx.monitor_post("/api/monitor/block", json!({"student_id": STUDENT}));
    assert_status(&block, 200, "监考终止应成功");
    assert_status(
        &fx.route(&get_csrf("/api/paper", peer(1)).token(&token)),
        401,
        "被终止后旧 token 必须立即失效",
    );

    let unblock = fx.monitor_post("/api/monitor/unblock", json!({"student_id": STUDENT}));
    assert_status(&unblock, 200, "解除封禁应成功");
    let again = fx.login_ok(STUDENT);
    assert_eq!(
        fx.switches_of(&again),
        2,
        "被终止/解除后重登，切屏累计必须保留"
    );
}

/// 同一学生多场次不串数据：场次 1 的切屏累计不能出现在不重叠的场次 2。
///
/// 累计表的键必须是 `(学号, 场次)`。**变异判定**：把键里的 `session_id` 去掉后，
/// 本用例必须变红（场次 2 会读到场次 1 的 2 次）。
#[test]
fn switch_count_does_not_leak_across_sessions() {
    let mut fx = Fixture::new("switch-cross-session");
    fx.setup_two_sessions(1, 0);
    let token1 = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token1, "blur"), 200, "场次 1 第一次切屏");
    fx.pass_switch_throttle(&token1);
    assert_status(&fx.web_event(&token1, "hidden"), 200, "场次 1 第二次切屏");
    assert_eq!(fx.switches_of(&token1), 2, "场次 1 应累计 2 次");

    // 时钟推进 1h+5s，进入场次 2（与场次 1 不重叠）：新场次必须从 0 开始。
    fx.setup_two_sessions(2, 3605);
    let token2 = fx.login_ok(STUDENT);
    assert_eq!(
        fx.switches_of(&token2),
        0,
        "场次 2 不能继承场次 1 的切屏数（键必须带 session_id）"
    );

    // 场次 1 自己的累计仍在：换场次不是清零，只是不串。
    fx.setup_two_sessions(1, 0);
    let token1b = fx.login_ok(STUDENT);
    assert_eq!(
        fx.switches_of(&token1b),
        2,
        "切回场次 1 后，它自己的累计应保留"
    );
}

/// 服务进程重启后累计清零（纯内存表）：跨场次/跨重启不落盘，与文档语义一致。
#[test]
fn switch_count_clears_on_server_restart() {
    let mut fx = Fixture::new("switch-restart");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");

    fx.restart();
    // 重启后旧 cookie 失效（内存状态全清），必须重登。
    let again = fx.login_ok(STUDENT);
    assert_eq!(
        fx.switches_of(&again),
        0,
        "服务进程重启后切屏累计清零（不落盘）"
    );
}

/// 登录与 `/api/time` 要给页面水印提供 student_id / session_id（旧页面忽略无影响）。
#[test]
fn login_and_time_expose_watermark_fields() {
    let fx = Fixture::new("watermark-fields");
    let login = json_body(&fx.login(STUDENT));
    assert_eq!(
        login["student_id"].as_u64(),
        Some(STUDENT),
        "登录响应缺学号"
    );
    assert!(
        login["session_id"].as_u64().is_some_and(|sid| sid > 0),
        "登录响应缺场次：{login}"
    );

    let token = token_from_cookie(&fx.login(STUDENT));
    let time = json_body(&fx.route(&get_csrf("/api/time", peer(1)).token(&token)));
    assert_eq!(
        time["student_id"].as_u64(),
        Some(STUDENT),
        "/api/time 缺学号"
    );
    assert_eq!(
        time["switches"].as_u64(),
        Some(0),
        "/api/time 应报告切屏次数（初始 0）"
    );
}

/// 旧页面不上报任何事件时，stats 里的切屏字段也要存在且为 0（前端按数字渲染）。
#[test]
fn stats_reports_zero_switches_for_silent_clients() {
    let fx = Fixture::new("web-event-silent-client");
    let _token = fx.login_ok(STUDENT);
    let stats = json_body(&fx.monitor_get("/api/monitor/stats"));
    let row = stats["students"]
        .as_array()
        .expect("students")
        .iter()
        .find(|row| row["id"].as_u64() == Some(STUDENT))
        .expect("名单里应有该学生");
    assert_eq!(row["switches"].as_u64(), Some(0), "没上报应是 0");
}

// ---------------------------------------------------------------- 切屏冻结与封存取证（#3）

/// 读取并解密答题卡文件（封存路径的共同断言工具）。
fn open_sheet_file(fx: &Fixture, path: &Path) -> answer_sheet::AnswerSheet {
    let bytes =
        std::fs::read(path).unwrap_or_else(|e| panic!("读取答题卡 {} 失败：{e}", path.display()));
    answer_sheet::open(&fx.app.k_manifest, &bytes).expect("答题卡应可校验")
}

/// 从交卷 / 收卷响应里的 `file` 打开封存的答题卡。
fn open_sheet_from_response(fx: &Fixture, resp: &Response) -> answer_sheet::AnswerSheet {
    let name = body_json(resp)["file"]
        .as_str()
        .unwrap_or_else(|| panic!("响应里应有 file：{:?}", resp.body))
        .to_string();
    open_sheet_file(fx, &fx.app.answers_dir.join(&name))
}

/// 学生交卷：答题卡 `focus_lost` 必须等于交卷那一刻的切屏累计；交卷后再上报不增长。
///
/// 为什么用 `review=free`：默认策略下交卷时浏览器的 cookie 被清掉，学生根本发不出
/// 后续上报；允许回看时会话保留，学生交完卷还会在页面上停留——这正是「封存后监考页
/// 数字继续涨、与卡里的取证值对不上」的真实场景。
#[test]
fn submit_seals_and_freezes_switch_count() {
    let mut fx = Fixture::new("focus-lost-submit");
    fx.set_review(common::model::StudentReviewPolicy::Free);
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");
    fx.pass_switch_throttle(&token);
    assert_status(&fx.web_event(&token, "hidden"), 200, "第二次切屏");
    assert_eq!(fx.switches_of(&token), 2, "交卷前应累计 2 次");

    let resp = fx.submit(&token);
    assert_status(&resp, 200, "交卷应成功");
    let sheet = open_sheet_from_response(&fx, &resp);
    assert_eq!(sheet.focus_lost, 2, "封存的答题卡必须带上切屏次数");

    // 交卷后再上报：接口仍 200（前端不该以为上报链路坏了），但计数已冻结。
    fx.pass_switch_throttle(&token); // 清掉节流时间戳，确保不是被 1 秒节流挡掉
    let after = fx.web_event(&token, "blur");
    assert_status(&after, 200, "交卷后上报仍应返回 200");
    assert_eq!(
        json_body(&after)["switches"].as_u64(),
        Some(2),
        "交卷后切屏计数必须冻结"
    );
    assert_eq!(fx.switches_of(&token), 2, "/api/time 也必须报告冻结值");

    // 监考页同样不能再变：否则老师看到的数字与答题卡（以及收据）对不上。
    let stats = fx.monitor_stats();
    let row = stats["students"]
        .as_array()
        .expect("students")
        .iter()
        .find(|row| row["id"].as_u64() == Some(STUDENT))
        .expect("名单里应有该学生");
    assert_eq!(
        row["switches"].as_u64(),
        Some(2),
        "监考页数字不得在封存后继续变"
    );
}

/// 场次结束后即使自动收卷还没跑（`submitted` 仍为 false），上报也不再增长。
///
/// 为什么单独测：冻结不能依赖 sweep 的时序——sweep 有退避重试，可能滞后；而
/// 「考试结束后次数固定」必须从 end 那一刻起成立。
#[test]
fn switch_count_freezes_after_window_end_even_before_sweep() {
    let mut fx = Fixture::new("switch-freeze-after-end");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");
    fx.pass_switch_throttle(&token);
    assert_status(&fx.web_event(&token, "hidden"), 200, "第二次切屏");
    assert_eq!(fx.switches_of(&token), 2);

    fx.expire_session();
    // 这里刻意不跑 sweep_tick：内存里仍是「未交卷」。
    fx.pass_switch_throttle(&token);
    let after = fx.web_event(&token, "blur");
    assert_status(&after, 200, "结束后上报仍应返回 200");
    assert_eq!(
        json_body(&after)["switches"].as_u64(),
        Some(2),
        "场次结束后计数必须冻结（不依赖自动收卷是否已跑）"
    );
}

/// 自动收卷（学生忘了交卷）封存的卡也带切屏次数。
#[test]
fn sweep_seals_switch_count_into_sheet() {
    let mut fx = Fixture::new("focus-lost-sweep");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");
    fx.pass_switch_throttle(&token);
    assert_status(&fx.web_event(&token, "hidden"), 200, "第二次切屏");

    fx.expire_session();
    sweep_tick(&fx.app);

    let files = fx.eea_files();
    assert_eq!(
        files.len(),
        1,
        "到点应收走 1 份答题卡，实际 {:?}",
        file_names(&files)
    );
    let sheet = open_sheet_file(&fx, &files[0]);
    assert_eq!(
        sheet.focus_lost, 2,
        "自动收卷的答题卡也要带上封存时的切屏次数"
    );
}

/// 监考强制收卷封存的卡也带切屏次数（三条封存路径不能有一条漏）。
#[test]
fn monitor_collect_seals_switch_count_into_sheet() {
    let fx = Fixture::new("focus-lost-monitor");
    let token = fx.login_ok(STUDENT);
    assert_status(&fx.web_event(&token, "blur"), 200, "第一次切屏");
    fx.pass_switch_throttle(&token);
    assert_status(&fx.web_event(&token, "hidden"), 200, "第二次切屏");

    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 200, "收卷应成功");
    let sheet = open_sheet_from_response(&fx, &resp);
    assert_eq!(
        sheet.focus_lost, 2,
        "监考收卷的答题卡也要带上封存时的切屏次数"
    );
}

/// 没切过屏的学生交卷：卡里 `focus_lost` 为 0（`verify-answer-sheet` 不显示该行）。
#[test]
fn submit_seals_zero_switch_count_for_silent_student() {
    let fx = Fixture::new("focus-lost-zero");
    let token = fx.login_ok(STUDENT);
    let resp = fx.submit(&token);
    assert_status(&resp, 200, "交卷应成功");
    let sheet = open_sheet_from_response(&fx, &resp);
    assert_eq!(sheet.focus_lost, 0, "没切过屏就是 0，不能凭空变成 1");
}

// ---------------------------------------------------------------- 答题卡收据（B2）

/// 读 `<answers-dir>/receipts.jsonl`（每行一个 JSON）。
fn receipts(f: &Fixture) -> Vec<Value> {
    let path = f.app.answers_dir.join(crate::receipt::RECEIPT_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("收据每行都应是 JSON"))
        .collect()
}

/// 学生交卷必须在答题卡目录写一条收据：文件哈希与链都能对上。
#[test]
fn submit_writes_receipt_with_hash_chain() {
    let f = Fixture::new("receipt-submit");
    let token = f.login_ok(STUDENT);
    let resp = f.submit(&token);
    assert_status(&resp, 200, "交卷应成功");
    let name = body_json(&resp)["file"]
        .as_str()
        .expect("响应里应有 file")
        .to_string();

    let lines = receipts(&f);
    assert_eq!(lines.len(), 1, "交卷应写 1 条收据，实际 {lines:?}");
    let line = &lines[0];
    assert_eq!(line["v"], json!(1));
    assert_eq!(line["student"], json!(STUDENT));
    assert_eq!(line["session"], json!(SESSION_ID));
    assert_eq!(line["file"], json!(name));
    let at = line["at"].as_u64().expect("at");
    assert!(at > 0, "收据要带服务端时间");

    // sha256 必须与磁盘上的答题卡一致。
    let bytes = std::fs::read(f.app.answers_dir.join(&name)).expect("答题卡应落盘");
    let expected_sha = crate::receipt::sha256_hex(&bytes);
    assert_eq!(line["sha256"], json!(expected_sha));

    // 首条 prev 为空，hash 按固定字段序可重算。
    assert_eq!(line["prev"], json!(""));
    let expected_hash =
        crate::receipt::chain_hash("", &name, &expected_sha, at, STUDENT, SESSION_ID);
    assert_eq!(
        line["hash"],
        json!(expected_hash),
        "收据 hash 必须能按固定字段序重算"
    );
}

/// 重复交卷（幂等）不能重复写收据。
#[test]
fn duplicate_submit_does_not_duplicate_receipt() {
    let f = Fixture::new("receipt-dup");
    let token = f.login_ok(STUDENT);
    assert_status(&f.submit(&token), 200, "首次交卷");
    assert_status(&f.submit(&token), 200, "重复交卷应幂等");
    assert_eq!(receipts(&f).len(), 1, "重复交卷不得写第二条收据");
}

/// 自动收卷（sweep）也走同一条封存路径，必须同样留下收据。
#[test]
fn auto_sweep_writes_receipt() {
    let mut f = Fixture::new("receipt-sweep");
    let _token = f.login_ok(STUDENT);
    f.expire_session();
    sweep_tick(&f.app);

    let lines = receipts(&f);
    assert_eq!(lines.len(), 1, "自动收卷应写 1 条收据，实际 {lines:?}");
    let name = lines[0]["file"].as_str().expect("file").to_string();
    let bytes = std::fs::read(f.app.answers_dir.join(&name)).expect("答题卡应落盘");
    assert_eq!(
        lines[0]["sha256"],
        json!(crate::receipt::sha256_hex(&bytes)),
        "收据里的哈希必须与磁盘文件一致"
    );
}

/// 监考强制收卷同样要写收据（复用 seal_and_export，路径不能漏）。
#[test]
fn monitor_collect_writes_receipt() {
    let fx = Fixture::new("receipt-monitor");
    let _token = fx.login_ok(STUDENT);
    let resp = fx.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT}));
    assert_status(&resp, 200, "监考收卷应成功");
    let lines = receipts(&fx);
    assert_eq!(lines.len(), 1, "监考收卷应写 1 条收据，实际 {lines:?}");
    assert_eq!(lines[0]["student"], json!(STUDENT));
}

/// 「卡坏了重新导出」会写出同名但内容不同的卡：必须追加第二条收据，
/// 且 `prev` 指向前一条 `hash`（链是连续的，不是各自独立）。
#[test]
fn re_export_after_damaged_sheet_links_chain() {
    let f = Fixture::new("receipt-rechain");
    let token = f.login_ok(STUDENT);
    let first = f.submit(&token);
    let name = body_json(&first)["file"]
        .as_str()
        .expect("file")
        .to_string();

    // 模拟「状态说已交卷，但卡坏了/丢了」：删掉文件再交卷，服务端会重写一份。
    std::fs::remove_file(f.app.answers_dir.join(&name)).expect("删掉答题卡");
    let second = f.submit(&token);
    assert_status(&second, 200, "重新导出应成功");
    assert_eq!(body_json(&second)["file"], json!(name), "同名重写");

    let lines = receipts(&f);
    assert_eq!(lines.len(), 2, "重写一张卡应追加第二条收据，实际 {lines:?}");
    let first_hash = lines[0]["hash"].as_str().expect("hash");
    assert_eq!(
        lines[1]["prev"],
        json!(first_hash),
        "第二条收据的 prev 必须指向前一条 hash"
    );
    let at = lines[1]["at"].as_u64().expect("at");
    let sha = lines[1]["sha256"].as_str().expect("sha256");
    assert_eq!(
        lines[1]["hash"],
        json!(crate::receipt::chain_hash(
            first_hash, &name, sha, at, STUDENT, SESSION_ID
        )),
        "链式哈希必须覆盖 prev"
    );
}

// ---------------------------------------------------------------------------
// 13. v1.13.4：监考收卷 pending_seal / block-unblock 行 / 慢连接 / 保存限速
// ---------------------------------------------------------------------------

/// 构造带监考令牌的写请求（给需要在线程里发起的用例；`Fixture::monitor_post` 借用 &self）。
fn monitor_write_req(app: &App, path: &str, body: Value) -> Request {
    let mut req = post_json(path, body, peer(1)).csrf();
    req.headers
        .insert("x-monitor-token".into(), app.monitor_token.clone());
    req
}

/// 答卷内容转成「按题目 id 可读的字符串」，供断言封存后的答案。
fn sheet_answer(sheet: &common::answer_sheet::AnswerSheet, qid: &str) -> Option<String> {
    let index = sheet.qids.iter().position(|id| id == qid)?;
    sheet.answers.get(index).cloned().flatten()
}

/// P1-2：监考**单人收卷**的锁外密封窗口内学生重登，新会话必须仍是已交卷；
/// 否则学生能继续改答案、二次交卷覆盖已封存的 `.eea`（收据按「最后一条为准」静默接受）。
#[test]
fn monitor_collect_relogin_during_seal_stays_submitted() {
    use std::sync::Barrier;

    let mut f = Fixture::new("collect-seal-relogin");
    // 允许回看：这样「重登后取卷」才能返回 200 并让断言看到 submitted（默认策略下
    // 重登后 paper 仍是 200 + paper=null，也能断言 submitted，但回看模式更接近真实竞态场景）。
    f.set_review(common::model::StudentReviewPolicy::Free);
    let old_token = f.login_ok(STUDENT);
    assert_status(&f.save(&old_token, "q-single", "B"), 200, "保存应成功");

    let app_collect = Arc::clone(&f.app);
    let app_login = Arc::clone(&f.app);
    let seal_started = Arc::new(Barrier::new(2));
    let login_done = Arc::new(Barrier::new(2));
    let _hook = HookGuard;
    {
        let started = Arc::clone(&seal_started);
        let done = Arc::clone(&login_done);
        seal_hook::set(Some(Arc::new(move |is_started: bool| {
            if is_started {
                started.wait();
                done.wait();
            }
        })));
    }

    let collect_thread = std::thread::spawn(move || {
        route(
            &app_collect,
            &monitor_write_req(
                &app_collect,
                "/api/monitor/collect",
                json!({"student_id": STUDENT}),
            ),
        )
    });

    seal_started.wait();
    // 密封进行中重登：login 必须按 pending_seal 把新会话强制标成已交卷。
    let login_resp = route(
        &app_login,
        &post_json("/api/login", json!({"student_id": STUDENT}), peer(2)).csrf(),
    );
    assert_status(&login_resp, 200, "密封期间重登必须成功");
    let new_token = token_from_cookie(&login_resp);
    assert_ne!(new_token, old_token, "重登必须换新 token");
    let during = f.paper_json(&new_token);
    assert_eq!(
        during["submitted"],
        json!(true),
        "密封窗口内重登，新会话必须立即按已交卷处理"
    );

    login_done.wait();
    let collected = collect_thread.join().expect("收卷线程不应 panic");
    assert_status(&collected, 200, "监考收卷应成功");

    // 收卷完成：新会话保持已交卷，不能再保存；重复交卷幂等；只有一份卡。
    let after = f.paper_json(&new_token);
    assert_eq!(after["submitted"], json!(true), "收卷完成仍须是已交卷");
    assert_status(
        &f.save(&new_token, "q-single", "C"),
        409,
        "封存后不能再改答案",
    );
    let again = f.submit(&new_token);
    assert_status(&again, 200, "重复交卷应幂等");
    assert_eq!(json_body(&again)["already"], json!(true));
    let files = f.eea_files();
    assert_eq!(files.len(), 1, "只能有一份答题卡，实际 {files:?}");
    // 卡里的答案仍是首次封存的 B，没被二次写入的 C 覆盖。
    let bytes = std::fs::read(&files[0]).expect("读答题卡");
    let sheet = answer_sheet::open(&f.app.k_manifest, &bytes).expect("答题卡应可校验");
    assert_eq!(
        sheet_answer(&sheet, "q-single").as_deref(),
        Some("B"),
        "已封存答题卡的内容不得被覆盖"
    );
    assert!(
        f.app.lock_state().pending_seal.is_empty(),
        "收卷第三段必须清掉 pending_seal"
    );
}

/// P1-2：批量收卷同样要在锁内登记 `pending_seal`（修复只覆盖单收会漏掉 collect-all）。
#[test]
fn monitor_collect_all_relogin_during_seal_stays_submitted() {
    use std::sync::Barrier;

    let mut f = Fixture::new("collect-all-seal-relogin");
    f.set_review(common::model::StudentReviewPolicy::Free);
    let old_token = f.login_ok(STUDENT);
    assert_status(&f.save(&old_token, "q-single", "B"), 200, "保存应成功");

    let app_collect = Arc::clone(&f.app);
    let app_login = Arc::clone(&f.app);
    let seal_started = Arc::new(Barrier::new(2));
    let login_done = Arc::new(Barrier::new(2));
    let _hook = HookGuard;
    {
        let started = Arc::clone(&seal_started);
        let done = Arc::clone(&login_done);
        seal_hook::set(Some(Arc::new(move |is_started: bool| {
            if is_started {
                started.wait();
                done.wait();
            }
        })));
    }

    let collect_thread = std::thread::spawn(move || {
        route(
            &app_collect,
            &monitor_write_req(
                &app_collect,
                "/api/monitor/collect-all",
                json!({"confirm": "收卷"}),
            ),
        )
    });

    seal_started.wait();
    let login_resp = route(
        &app_login,
        &post_json("/api/login", json!({"student_id": STUDENT}), peer(2)).csrf(),
    );
    assert_status(&login_resp, 200, "密封期间重登必须成功");
    let new_token = token_from_cookie(&login_resp);
    login_done.wait();
    let collected = collect_thread.join().expect("批量收卷线程不应 panic");
    assert_status(&collected, 200, "批量收卷应成功");
    assert_eq!(
        json_body(&collected)["collected"],
        json!([STUDENT]),
        "该生应被收卷：{}",
        String::from_utf8_lossy(&collected.body)
    );
    assert_eq!(
        f.paper_json(&new_token)["submitted"],
        json!(true),
        "批量收卷后重登会话必须仍是已交卷"
    );
    assert_status(&f.save(&new_token, "q-single", "C"), 409, "封存后不能再改");
    assert_eq!(f.eea_files().len(), 1, "只能有一份答题卡");
}

/// P1-2 配套：密封期间重登后，监考**终止**仍必须生效（最终 403 + 卡未被覆盖）。
#[test]
fn monitor_block_during_seal_cannot_be_undone_by_relogin() {
    use std::sync::Barrier;

    let f = Fixture::new("block-seal-relogin");
    let old_token = f.login_ok(STUDENT);
    assert_status(&f.save(&old_token, "q-single", "B"), 200, "保存应成功");

    let app_block = Arc::clone(&f.app);
    let app_login = Arc::clone(&f.app);
    let seal_started = Arc::new(Barrier::new(2));
    let login_done = Arc::new(Barrier::new(2));
    let _hook = HookGuard;
    {
        let started = Arc::clone(&seal_started);
        let done = Arc::clone(&login_done);
        seal_hook::set(Some(Arc::new(move |is_started: bool| {
            if is_started {
                started.wait();
                done.wait();
            }
        })));
    }

    let block_thread = std::thread::spawn(move || {
        route(
            &app_block,
            &monitor_write_req(
                &app_block,
                "/api/monitor/block",
                json!({"student_id": STUDENT, "reason": "违纪"}),
            ),
        )
    });

    seal_started.wait();
    let login_resp = route(
        &app_login,
        &post_json("/api/login", json!({"student_id": STUDENT}), peer(2)).csrf(),
    );
    assert_status(&login_resp, 200, "密封期间重登必须成功");
    let new_token = token_from_cookie(&login_resp);
    login_done.wait();
    let blocked = block_thread.join().expect("终止线程不应 panic");
    assert_status(&blocked, 200, "终止应成功");

    // 终止生效：旧/新 token 都失效，重新登录 403，答题卡内容仍是 B。
    assert_status(
        &f.route(&get("/api/paper", peer(1)).token(&old_token)),
        401,
        "旧 token 必须失效",
    );
    assert_status(
        &f.route(&get("/api/paper", peer(2)).token(&new_token)),
        401,
        "终止时吊销所有会话（含密封期间新建的）",
    );
    let relogin = f.login(STUDENT);
    assert_status(&relogin, 403, "被终止的学生不能重新登录");
    let files = f.eea_files();
    assert_eq!(files.len(), 1, "终止只写一份卡");
    let bytes = std::fs::read(&files[0]).expect("读答题卡");
    let sheet = answer_sheet::open(&f.app.k_manifest, &bytes).expect("答题卡应可校验");
    assert_eq!(
        sheet_answer(&sheet, "q-single").as_deref(),
        Some("B"),
        "终止封存的卡内容不得被覆盖"
    );
}

/// P1-4：有名单时，被终止学生必须仍以 `state=blocked` 出现在表格里，
/// `counts.blocked` 与行状态一致；解除后恢复为未登录。
#[test]
fn monitor_snapshot_lists_blocked_student_with_roster() {
    let mut f = Fixture::new("block-row-roster");
    f.set_roster(&[STUDENT, 2021002]);
    let token = f.login_ok(STUDENT);
    assert!(!token.is_empty());

    assert_status(
        &f.monitor_post(
            "/api/monitor/block",
            json!({"student_id": STUDENT, "reason": "违纪"}),
        ),
        200,
        "终止应成功",
    );

    let stats = f.monitor_stats();
    let rows = stats["students"].as_array().expect("students 数组");
    let row = rows
        .iter()
        .find(|row| row["id"] == json!(STUDENT))
        .unwrap_or_else(|| panic!("被终止学生必须仍有一行：{stats}"));
    assert_eq!(row["state"], "blocked", "被终止学生必须输出 blocked 状态");
    assert_eq!(row["session"], 0, "无活动会话时 session 必须是 0");
    assert_eq!(row["answered"], 0);
    assert_eq!(row["total"], 0);
    assert!(row["last_seen"].is_null(), "无会话时 last_seen 为 null");
    assert!(
        row["blocked_reason"]["reason"] == json!("违纪"),
        "必须保留终止原因对象：{row}"
    );
    assert_eq!(
        stats["counts"]["blocked"],
        json!(1),
        "counts.blocked 必须与 blocked 行数一致：{stats}"
    );
    assert_eq!(stats["counts"]["not_logged_in"], json!(1), "另一位未登录");

    // 解除：行恢复为未登录（没有会话、没被终止），计数归零。
    assert_status(
        &f.monitor_post("/api/monitor/unblock", json!({"student_id": STUDENT})),
        200,
        "解除应成功",
    );
    let stats = f.monitor_stats();
    let rows = stats["students"].as_array().expect("students 数组");
    let row = rows
        .iter()
        .find(|row| row["id"] == json!(STUDENT))
        .expect("解除后名单里的学生仍应有一行");
    assert_eq!(row["state"], "not_logged_in", "解除后应回到未登录");
    assert!(row["blocked_reason"].is_null(), "解除后不得再有终止原因");
    assert_eq!(stats["counts"]["blocked"], json!(0));
}

/// P1-4 补漏：**没有 `--roster`** 时，被终止学生原来会整行从表格消失
/// （`students=[]` 而 `counts.blocked=1`），老师连「谁被终止」都看不到。
#[test]
fn monitor_snapshot_lists_blocked_student_without_roster() {
    let f = Fixture::new("block-row-no-roster");
    assert!(!f.app.roster_known, "fixture 默认没有名单");
    let _token = f.login_ok(STUDENT);
    assert_status(
        &f.monitor_post(
            "/api/monitor/block",
            json!({"student_id": STUDENT, "reason": "监护终止"}),
        ),
        200,
        "终止应成功",
    );

    let stats = f.monitor_stats();
    let rows = stats["students"].as_array().expect("students 数组");
    assert_eq!(rows.len(), 1, "无名单时被终止学生仍必须列出：{stats}");
    assert_eq!(rows[0]["id"], json!(STUDENT));
    assert_eq!(rows[0]["state"], "blocked");
    assert_eq!(stats["counts"]["blocked"], json!(1));
    assert_eq!(
        stats["counts"]["not_logged_in"],
        json!(0),
        "没有人处于未登录（只有一行 blocked）"
    );
    assert_eq!(stats["roster_known"], json!(false), "仍要标明名单未提供");

    // 解除后：没有会话、没有名单、也不再被封禁 → 表格为空（回到「只列已登录」）。
    assert_status(
        &f.monitor_post("/api/monitor/unblock", json!({"student_id": STUDENT})),
        200,
        "解除应成功",
    );
    let stats = f.monitor_stats();
    assert_eq!(
        stats["students"].as_array().map(Vec::len),
        Some(0),
        "解除后无会话无名单时应没有行：{stats}"
    );
    assert_eq!(stats["counts"]["blocked"], json!(0));
}

/// V-P2-2：同一学生短时间刷保存必须被按学生限速挡下（429），正常前端远达不到。
#[test]
fn save_rate_limit_blocks_burst_saves() {
    let f = Fixture::new("save-rate-limit");
    let token = f.login_ok(STUDENT);
    let mut hit_limit = false;
    for index in 0..SAVE_RATE_MAX + 5 {
        let resp = f.save(&token, "q-single", &format!("A{index}"));
        if resp.status == 429 {
            hit_limit = true;
            assert!(
                err_msg(&resp).contains("保存太频繁"),
                "429 文案要说清限速：{}",
                err_msg(&resp)
            );
            break;
        }
        assert_status(&resp, 200, "未到限速前保存应成功");
    }
    assert!(hit_limit, "连续 {} 次保存必须触发限速", SAVE_RATE_MAX);
}

/// P3-08：并发保存的磁盘丢更新——旧序号快照不得覆盖新序号快照。
#[test]
fn stale_snapshot_seq_cannot_overwrite_newer_state() {
    let f = Fixture::new("persist-seq");
    let token = f.login_ok(STUDENT);
    let newer = BTreeMap::from([("q-single".to_string(), "A".to_string())]);
    let older = BTreeMap::from([("q-single".to_string(), "B".to_string())]);
    assert_eq!(
        f.app
            .persist_state(
                Some(&token),
                STUDENT,
                SESSION_ID,
                &newer,
                false,
                None,
                0,
                false,
                false,
                5,
            )
            .expect("新序号写盘"),
        PersistOutcome::Written
    );
    assert_eq!(
        f.app
            .persist_state(
                Some(&token),
                STUDENT,
                SESSION_ID,
                &older,
                false,
                None,
                0,
                false,
                false,
                3,
            )
            .expect("旧序号写盘"),
        PersistOutcome::SkippedStale,
        "更旧的快照必须被丢弃"
    );
    let restored = f.app.load_state(STUDENT, SESSION_ID).expect("状态文件");
    assert_eq!(
        restored.answers.get("q-single").map(String::as_str),
        Some("A"),
        "磁盘上必须是最新快照的内容"
    );
}

/// V-P2-1：慢连接必须撞「请求头绝对截止时间」而不是靠单次 read 超时无限维持。
///
/// 两种确定性验证（都不 sleep）：
/// 1. 截止时间已经过去 → 第一次循环就返回 `TimedOut`（与「read 有没有返回数据」无关）；
/// 2. 读超时（真实环境由 socket 的 SO_RCVTIMEO 产生 `WouldBlock`/`TimedOut`）→ 同样
///    收敛成 `TimedOut`，由 `serve` 回 408 而不是静默断开。
#[test]
fn slow_connection_is_bounded_by_absolute_deadline() {
    struct TimeoutReader;
    impl std::io::Read for TimeoutReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "模拟 socket 读超时（slowloris）",
            ))
        }
    }
    let now = std::time::Instant::now();
    let outcome = read_request_with_deadlines(
        &mut TimeoutReader,
        None,
        peer(1),
        now + std::time::Duration::from_secs(5),
        now + std::time::Duration::from_secs(10),
    )
    .expect("超时不是 IO 错误，应返回 TimedOut");
    assert!(
        matches!(outcome, ReadOutcome::TimedOut),
        "单次读超时必须被识别为 TimedOut（serve 回 408）"
    );

    // 绝对截止时间已过：即使对端能立刻返回数据，也必须超时。
    struct OneByteThenTimeout(bool);
    impl std::io::Read for OneByteThenTimeout {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.0 {
                self.0 = true;
                buf[0] = b'G'; // 只发一个字节，永远凑不出请求头结束标记
                return Ok(1);
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "再等就超时",
            ))
        }
    }
    let expired = now
        .checked_sub(std::time::Duration::from_millis(1))
        .unwrap_or(now);
    let outcome = read_request_with_deadlines(
        &mut OneByteThenTimeout(false),
        None,
        peer(1),
        expired,
        expired,
    )
    .expect("解析不应 panic");
    assert!(
        matches!(outcome, ReadOutcome::TimedOut),
        "请求头绝对截止时间已过时必须 TimedOut（不能靠每次 read 重新计时）"
    );
}

/// P3-04：HTTP 解析边界——重复 / 非法 Content-Length、版本、缺 CL、TE+CL。
#[test]
fn read_request_rejects_malformed_http() {
    use std::io::Cursor;

    let parse = |bytes: &[u8]| {
        let now = std::time::Instant::now();
        read_request_with_deadlines(
            &mut Cursor::new(bytes.to_vec()),
            None,
            peer(1),
            now + std::time::Duration::from_secs(5),
            now + std::time::Duration::from_secs(5),
        )
        .expect("解析不应 panic")
    };
    let cases: Vec<(&[u8], &str)> = vec![
        (
            b"POST /api/login HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n{}",
            "重复的 Content-Length",
        ),
        (
            b"POST /api/login HTTP/1.1\r\nContent-Length: abc\r\n\r\n",
            "Content-Length 不是合法数字",
        ),
        (
            b"GET / HTTP/2.0\r\nHost: x\r\n\r\n",
            "不支持的 HTTP 版本",
        ),
        (
            b"POST /api/login HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\nabc",
            "同时出现 Transfer-Encoding 与 Content-Length",
        ),
        (
            b"POST /api/login HTTP/1.1\r\nHost: x\r\n\r\n",
            "缺少 Content-Length",
        ),
    ];
    for (raw, expected) in cases {
        match parse(raw) {
            ReadOutcome::BadRequest(why) => {
                assert!(
                    why.contains(expected),
                    "错误应包含「{expected}」，实际：{why}"
                )
            }
            ReadOutcome::LengthRequired => {
                assert!(
                    expected.contains("缺少 Content-Length"),
                    "实际：LengthRequired"
                )
            }
            other => panic!(
                "畸形请求应被拒绝（{expected}），实际 {}",
                match other {
                    ReadOutcome::Request(_) => "Request".to_string(),
                    ReadOutcome::Oversized(_) => "Oversized".to_string(),
                    ReadOutcome::Chunked => "Chunked".to_string(),
                    ReadOutcome::BadRequest(why) => why,
                    ReadOutcome::LengthRequired => "LengthRequired".to_string(),
                    ReadOutcome::TimedOut => "TimedOut".to_string(),
                    ReadOutcome::Closed => "Closed".to_string(),
                }
            ),
        }
    }
}

/// P3-04：HEAD / OPTIONS 必须是 405（而不是带 body 的 404），并给 Allow 头。
#[test]
fn head_and_options_get_405_with_allow() {
    let f = Fixture::new("http-methods");
    for method in ["HEAD", "OPTIONS"] {
        let resp = f.route(&request(method, "/", peer(1), Vec::new()));
        assert_status(&resp, 405, &format!("{method} 必须 405"));
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "Allow" && v.contains("GET")),
            "{method} 响应必须带 Allow 头：{:?}",
            resp.headers
        );
    }
}

/// P3-10：状态文件里的 `exported` 文件名必须过白名单，不得被拼成路径。
#[test]
fn valid_sheet_name_rejects_path_components() {
    assert!(valid_sheet_name("answers-2021001-1-0123abcd.eea"));
    for bad in [
        "../answers-2021001-1-0123abcd.eea",
        "answers-2021001-1-0123abcd.eea/../../x",
        "answers-2021001-1-0123abcd.EEA",
        "answers-9999999999999-1-0123abcd.eea.exe",
        "answers--1-0123abcd.eea",
        "answers-2021001-1-0123abcd-.eea",
        "answers-2021001-1-0123abcde.eea",
        "answers-2021001-1-zzzzzzzz.eea",
    ] {
        assert!(!valid_sheet_name(bad), "文件名应被拒绝：{bad}");
    }
}

/// P3-07：封存阶段 panic 必须回滚抢占，学生能继续答题/重试交卷，而不是永久 503。
#[test]
fn seal_panic_rolls_back_and_allows_retry() {
    let f = Fixture::new("seal-panic");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");

    let _hook = HookGuard;
    seal_hook::set(Some(Arc::new(|started: bool| {
        if started {
            panic!("模拟封存阶段第三方代码 panic");
        }
    })));
    let resp = f.submit(&token);
    assert_status(&resp, 500, "panic 必须被收敛为一次普通失败");
    assert!(
        f.app.lock_state().pending_seal.is_empty(),
        "panic 后封存标记必须被清掉（否则该生永久 Busy）"
    );
    // 学生还能继续作答并重试交卷。
    seal_hook::set(None);
    assert_status(
        &f.save(&token, "q-single", "C"),
        200,
        "panic 后应能继续保存",
    );
    assert_status(&f.submit(&token), 200, "panic 后重试交卷应成功");
    assert_eq!(f.eea_files().len(), 1, "重试只写一份卡");
}

/// P1-3：网页填空/改错格式错误必须明确 400（不再静默存下错误格式、判 0 分）。
#[test]
fn fill_answer_with_too_many_lines_is_rejected_over_http() {
    let f = Fixture::new("fill-format");
    let token = f.login_ok(STUDENT);
    let bad = f.save(&token, "q-fill", "一\n二\n三");
    assert_status(&bad, 400, "超过空数的填空行必须拒绝");
    assert!(
        err_msg(&bad).contains("2 个空"),
        "错误要说明本题空数：{}",
        err_msg(&bad)
    );
    let ok = f.save(&token, "q-fill", "一\n二");
    assert_status(&ok, 200, "合法填空应保存");
}

/// P1-3：改错题无行号（多行代码无法推断）必须明确 400；带行号（含全角冒号）接受。
#[test]
fn fix_answer_format_is_validated_over_http() {
    let f = Fixture::with_fix_question("fix-format");
    let token = f.login_ok(STUDENT);
    let qids = f.qids(&token);
    assert!(qids.iter().any(|q| q == "q-fix"), "测试卷应含改错题");

    let no_line = f.save(&token, "q-fix", "return x*x;");
    assert_status(&no_line, 400, "无行号的改错答案必须明确拒绝");
    assert!(
        err_msg(&no_line).contains("行号") && err_msg(&no_line).contains("未保存"),
        "错误要说明格式与后果：{}",
        err_msg(&no_line)
    );
    for (input, label) in [
        ("2 return x*x;", "半角空格"),
        ("2：return x*x;", "全角冒号"),
        ("第 2 处：return x*x;", "处标记"),
    ] {
        let ok = f.save(&token, "q-fix", input);
        assert_status(&ok, 200, &format!("{label} 应被接受"));
        let data = f.paper_json(&token);
        assert_eq!(
            data["answer_text"]["q-fix"].as_str(),
            Some("2 return x*x;"),
            "{label} 回显不应变形"
        );
    }
}

/// P3-03：被终止学生的登录原因只在 PIN 正确时返回；PIN 错时与普通失败同样文案，
/// 未认证脚本无法枚举「谁被终止、原因是什么」。
#[test]
fn blocked_login_requires_correct_pin_before_revealing_reason() {
    let f = Fixture::with_pins("block-pin");
    let token = f.login_ok_pin(STUDENT, Some(PIN));
    assert!(!token.is_empty());
    assert_status(
        &f.monitor_post(
            "/api/monitor/block",
            json!({"student_id": STUDENT, "reason": "携带小抄"}),
        ),
        200,
        "终止应成功",
    );

    let wrong_pin = f.login_from(peer(3), STUDENT, Some("000000"));
    assert_status(&wrong_pin, 401, "PIN 错应 401");
    assert!(
        !err_msg(&wrong_pin).contains("监考"),
        "PIN 错时不得泄露「已被终止」：{}",
        err_msg(&wrong_pin)
    );

    let correct_pin = f.login_from(peer(3), STUDENT, Some(PIN));
    assert_status(&correct_pin, 403, "正确 PIN 后应知道被终止");
    assert!(
        err_msg(&correct_pin).contains("携带小抄"),
        "应给出终止原因：{}",
        err_msg(&correct_pin)
    );
}

/// P3-09：登录/保存限速表必须按窗口清理，长期运行不缓慢增长。
#[test]
fn prune_rate_tables_drops_expired_entries() {
    let mut state = State::default();
    let now = 10_000;
    state.attempts.insert(peer(1), (3, now - 1));
    state.attempts.insert(peer(2), (3, now - 120));
    state.attempts_student.insert(STUDENT, (3, now - 120));
    state.save_rate.insert((STUDENT, SESSION_ID), (now - 1, 3));
    state.save_rate.insert((999, SESSION_ID), (now - 100, 3));
    state.paper_rate.insert((STUDENT, SESSION_ID), (now - 1, 3));
    state.paper_rate.insert((999, SESSION_ID), (now - 100, 3));
    prune_rate_tables(&mut state, now);
    assert!(state.attempts.contains_key(&peer(1)), "窗口内的条目应保留");
    assert!(!state.attempts.contains_key(&peer(2)), "过期 IP 条目应清理");
    assert!(
        !state.attempts_student.contains_key(&STUDENT),
        "过期学号条目应清理"
    );
    assert!(
        state.save_rate.contains_key(&(STUDENT, SESSION_ID)),
        "窗口内保存计数保留"
    );
    assert!(
        !state.save_rate.contains_key(&(999, SESSION_ID)),
        "过期保存计数应清理"
    );
    assert!(
        state.paper_rate.contains_key(&(STUDENT, SESSION_ID)),
        "窗口内取卷计数保留"
    );
    assert!(
        !state.paper_rate.contains_key(&(999, SESSION_ID)),
        "过期取卷计数应清理"
    );
}

/// 登录页必须按包内 header 告诉学生「本场是否启用 PIN」（P3 UX）。
#[test]
fn index_html_reports_pin_requirement() {
    // `Fixture` 持有全局 `SERIAL` 锁到用例结束；两个 fixture 必须串行创建，
    // 否则第二个会在 `SERIAL.lock()` 上自锁（本仓库 fixture 的已约定用法）。
    {
        let f = Fixture::new("index-pin-none");
        let html = index_html(&f.app);
        assert!(
            html.contains("本场未启用 PIN"),
            "无 PIN 包应有「PIN 留空即可」提示"
        );
    }
    let pinned = Fixture::with_pins("index-pin-on");
    let html = index_html(&pinned.app);
    assert!(
        html.contains("本场启用了 PIN"),
        "有 PIN 包应提示输入 6 位 PIN"
    );
}

// ---------------------------------------------------------------------------
// 16. v1.13.6 检视修复：锁外解析/序列化、限速语义、握手截止、sealed、P3 收口
// ---------------------------------------------------------------------------

/// `/api/answer` 解析阶段「此刻没有持全局状态锁」的观察器。
///
/// 用 `try_lock` 断言（同线程里锁被自己持有时必然失败），是确定性断言而不是计时。
/// Drop 时卸载，用例 panic 也不会污染后续用例（`state_guard_hook` 是进程级单例）。
struct StateGuardProbe {
    saw_unlocked: Arc<AtomicBool>,
}

impl StateGuardProbe {
    fn install(app: &Arc<App>, label: &'static str) -> Self {
        let saw_unlocked = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&saw_unlocked);
        let app = Arc::clone(app);
        let observer: state_guard_hook::Observer = Arc::new(move |hit: &'static str| {
            if hit == label {
                flag.store(app.state.try_lock().is_ok(), Ordering::SeqCst);
            }
        });
        state_guard_hook::set(Some(observer));
        Self { saw_unlocked }
    }

    fn assert_unlocked(&self, what: &str) {
        assert!(
            self.saw_unlocked.load(Ordering::SeqCst),
            "没有观察到「{what}在锁外执行」：钩子未触发，或该阶段又被放回全局锁内"
        );
    }
}

impl Drop for StateGuardProbe {
    fn drop(&mut self) {
        state_guard_hook::set(None);
    }
}

/// P1-4：接近 1 MiB 的填空解析必须在**全局状态锁之外**执行。
#[test]
fn large_answer_is_normalized_outside_state_lock() {
    let f = Fixture::new("answer-lock-scope");
    let token = f.login_ok(STUDENT);
    let probe = StateGuardProbe::install(&f.app, "answer");
    // 两行、合计接近 1 MiB：旧实现会在锁内逐行 normalize + 分配。
    let big = format!("{}\n{}", "a".repeat(500_000), "b".repeat(500_000));
    let resp = f.save(&token, "q-fill", &big);
    assert_status(&resp, 200, "接近上限的两行填空答案应保存成功");
    probe.assert_unlocked("answer_parse::normalize");
}

/// P1-4：行数上限必须在构造中间结果之前生效（否则 1 MiB 全换行 = 50 万次分配）。
#[test]
fn oversized_line_count_is_rejected_quickly() {
    let f = Fixture::new("answer-line-budget");
    let token = f.login_ok(STUDENT);
    let huge = "\n".repeat(100_000);
    let started = std::time::Instant::now();
    let resp = f.save(&token, "q-fill", &huge);
    assert_status(&resp, 400, "行数超限必须 400");
    assert!(
        err_msg(&resp).contains("行"),
        "错误要说明行数上限：{}",
        err_msg(&resp)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "行数上限应在构造前快速拒绝，实际耗时 {:?}",
        started.elapsed()
    );
}

/// P1-5：前端「逐键输入」真实产生的 payload 不会 400；服务端对半填行仍严格拒绝。
///
/// 与 `answer_parse` 的单测互补：这里走完整 HTTP 路径（鉴权 → 限速 → 解析 → 写盘）。
#[test]
fn per_keystroke_fix_input_never_gets_400() {
    let f = Fixture::with_fix_question("fix-keystroke");
    let token = f.login_ok(STUDENT);
    // 学生自然顺序：先填行号，再逐字输入改正代码。修复后的前端只在「行号与代码都非空」
    // 时才提交，因此实际发出的 payload 依次是这些（首字符 "2 " 半填状态不会被发出）。
    for value in ["2 r", "2 re", "2 ret", "2 retu", "2 return x*x;"] {
        let resp = f.save(&token, "q-fix", value);
        assert_status(&resp, 200, &format!("逐键输入 {value:?} 不应 400"));
    }
    // 服务端保持严格：旧前端的半填 payload 必须是 400（不能静默收下残缺答案）。
    // 注意：`"2 "` 的尾随空格在解析前会被 trim 掉，此时按「没有行号、答案=2」处理，
    // 报的是「每行应为「行号 改正后的代码」」而不是「缺少改正后的代码」——同样是 400 且
    // 说明「未保存」，这里只断言这两点，不锁死具体文案分支。
    let half = f.save(&token, "q-fix", "2 ");
    assert_status(&half, 400, "半填行必须继续 400");
    assert!(
        err_msg(&half).contains("未保存") && err_msg(&half).contains("行号"),
        "错误要说明格式与后果：{}",
        err_msg(&half)
    );
}

/// P2-1：取卷的整卡构造与序列化必须在**全局状态锁之外**执行。
#[test]
fn paper_serialization_runs_outside_state_lock() {
    let f = Fixture::new("paper-lock-scope");
    let token = f.login_ok(STUDENT);
    f.seed_answer(&token, "q-single", &"x".repeat(1_000_000));
    let probe = StateGuardProbe::install(&f.app, "paper");
    let data = f.paper_json(&token);
    assert_eq!(
        data["answers"]["q-single"].as_str().map(str::len),
        Some(1_000_000),
        "1 MiB 作答必须原样下发"
    );
    probe.assert_unlocked("paper 整卡构造/序列化");
}

/// P3：保存限速只对「通过的保存」计数——格式错误/已交卷的重试不再消耗额度。
#[test]
fn failed_saves_do_not_consume_save_quota() {
    let f = Fixture::new("save-rate-failures");
    let token = f.login_ok(STUDENT);
    for _ in 0..SAVE_RATE_MAX + 5 {
        let resp = f.save(&token, "q-fill", "一\n二\n三");
        assert_status(&resp, 400, "格式错误应 400（且不消耗保存额度）");
    }
    let ok = f.save(&token, "q-fill", "一\n二");
    assert_status(&ok, 200, "失败请求不占额度：随后一次合法保存仍应成功");
}

/// P3/P2-4：保存 429 必须带 `Retry-After`（前端据它做指数退避 + 尊重服务端等待时间）。
#[test]
fn save_rate_limit_returns_retry_after() {
    let f = Fixture::new("save-rate-retry-after");
    let token = f.login_ok(STUDENT);
    {
        // 直接把窗口计数打到上限，避免真的写 60 次状态文件。
        let mut state = f.app.lock_state();
        state
            .save_rate
            .insert((STUDENT, SESSION_ID), (f.app.now(), SAVE_RATE_MAX));
    }
    let resp = f.save(&token, "q-single", "A");
    assert_status(&resp, 429, "打满限速后必须 429");
    let retry_after = resp
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Retry-After"))
        .map(|(_, value)| value.clone())
        .unwrap_or_else(|| panic!("429 必须带 Retry-After：{:?}", resp.headers));
    let seconds: u64 = retry_after.parse().expect("Retry-After 应是秒数");
    assert!(
        (1..=SAVE_RATE_WINDOW_SECS).contains(&seconds),
        "Retry-After 应在窗口内：{seconds}"
    );
    assert!(err_msg(&resp).contains("保存太频繁"));
}

/// P2-1：`/api/paper` 也有按学生限速，429 带 `Retry-After`。
#[test]
fn paper_rate_limit_returns_retry_after() {
    let f = Fixture::new("paper-rate-retry-after");
    let token = f.login_ok(STUDENT);
    {
        let mut state = f.app.lock_state();
        state
            .paper_rate
            .insert((STUDENT, SESSION_ID), (f.app.now(), PAPER_RATE_MAX));
    }
    let resp = f.route(&get_csrf("/api/paper", peer(1)).token(&token));
    assert_status(&resp, 429, "打满取卷限速后必须 429");
    assert!(
        resp.headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Retry-After")
                && value.parse::<u64>().is_ok()),
        "取卷 429 必须带 Retry-After 秒数：{:?}",
        resp.headers
    );
    assert!(
        err_msg(&resp).contains("取卷太频繁"),
        "文案要说清是取卷限速：{}",
        err_msg(&resp)
    );
}

/// 可以在内存里跑 `serve()` 的读写流（`Cursor` 读输入、`Vec` 收输出）。
struct DuplexStream {
    input: std::io::Cursor<Vec<u8>>,
    output: Vec<u8>,
}

impl DuplexStream {
    fn new(input: Vec<u8>) -> Self {
        Self {
            input: std::io::Cursor::new(input),
            output: Vec::new(),
        }
    }
}

impl std::io::Read for DuplexStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.input.read(buf)
    }
}

impl std::io::Write for DuplexStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// P3：HEAD 的 405 响应**不得带 body**（RFC 9110：HEAD 响应与 GET 同头、无正文）。
#[test]
fn head_request_response_has_no_body() {
    let f = Fixture::new("head-no-body");
    let request = b"HEAD / HTTP/1.1\r\nHost: t\r\n\r\n".to_vec();
    let mut stream = DuplexStream::new(request);
    serve(&f.app, &mut stream, peer(1), None).expect("serve 应正常结束");
    let text = String::from_utf8_lossy(&stream.output).to_string();
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("响应缺少头尾分隔：{text:?}"));
    assert!(head.starts_with("HTTP/1.1 405"), "HEAD 应 405：{head}");
    assert!(
        head.to_ascii_lowercase().contains("allow: get, post, put"),
        "405 必须带 Allow：{head}"
    );
    assert!(
        body.is_empty(),
        "HEAD 响应不得带 message body，实际多出 {} 字节：{body:?}",
        body.len()
    );
    // Content-Length 仍按「对应 GET 的正文长度」给出（不是 0 才算正确）。
    assert!(
        head.to_ascii_lowercase().contains("content-length: "),
        "HEAD 也应给出 Content-Length：{head}"
    );
}

/// P2-5：连接上限 / `ConnSlot` / 503 拒绝路径的**真实接线**用例（旧实现只有 node 里的
/// 字符串 `includes` 当门禁，把 `ConnSlot::acquire` 删掉两套测试仍可能全绿）。
#[test]
fn connection_slot_limit_returns_503_and_restores_slots() {
    use std::io::Read as _;
    use std::net::{TcpListener, TcpStream};

    let mut f = Fixture::new("conn-slot-503");
    {
        let app = Arc::get_mut(&mut f.app).expect("fixture 刚建好，Arc 应唯一");
        app.max_conns = 1;
        app.max_conns_per_ip = 1;
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let app = Arc::clone(&f.app);
    let server = std::thread::spawn(move || {
        // 第一条连接占住唯一槽位（客户端不发请求，服务端阻塞在请求头读取上）。
        let (first, _) = listener.accept().expect("accept 第一条");
        let first_app = Arc::clone(&app);
        let holder = std::thread::spawn(move || handle(first_app, first));
        for _ in 0..300 {
            if app.conns.load(Ordering::SeqCst) == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // 第二条连接超过上限：必须收到可读的明文 503。
        let (second, _) = listener.accept().expect("accept 第二条");
        handle(Arc::clone(&app), second).expect("超限连接应回 503 后正常结束");
        holder
    });
    let slow = TcpStream::connect(("127.0.0.1", port)).expect("连第一条");
    std::thread::sleep(std::time::Duration::from_millis(100));
    let mut rejected = TcpStream::connect(("127.0.0.1", port)).expect("连第二条");
    rejected
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("设读超时");
    // 响应分多次到达（头/体可能在不同 TCP 段）：读到 EOF 为止再断言。
    let mut response = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match rejected.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&response).to_string();
    assert!(
        text.starts_with("HTTP/1.1 503"),
        "超限连接应收到可读的 503，实际：{text:?}"
    );
    assert!(text.contains("连接数过多"), "503 文案要可行动：{text}");
    assert!(
        f.app.rejected_conns.load(Ordering::SeqCst) >= 1,
        "拒绝计数必须递增（诊断「上限撞了还是防火墙拦了」）"
    );
    // 第一条连接关闭后，服务端线程结束、槽位必须归还（RAII）。
    drop(slow);
    let holder = server.join().expect("server 线程");
    let _ = holder.join().expect("第一条连接处理线程");
    for _ in 0..300 {
        if f.app.conns.load(Ordering::SeqCst) == 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(
        f.app.conns.load(Ordering::SeqCst),
        0,
        "连接槽位必须在连接结束后归还"
    );
}

/// P2-2：TLS 握手有**绝对**截止时间——连上不发数据必须在 deadline 内被断开。
#[test]
fn tls_slow_handshake_is_closed_at_deadline() {
    use std::io::Read as _;
    use std::net::{TcpListener, TcpStream};

    let mut f = Fixture::new("tls-handshake-deadline");
    let tls_fixture = test_tls("handshake-deadline");
    f.set_tls(Arc::clone(&tls_fixture.config));
    let app = Arc::clone(&f.app);
    let listener = TcpListener::bind("127.0.0.1:0").expect("绑定");
    let port = listener.local_addr().expect("地址").port();
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept");
        handle_with_deadline(app, stream, std::time::Duration::from_millis(150))
    });
    let mut client = TcpStream::connect(("127.0.0.1", port)).expect("连接");
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(3)))
        .expect("设读超时");
    // 连上后**什么都不发**：旧实现会挂在 5 s 的单次读超时上，slowloris 可长期占槽位。
    let started = std::time::Instant::now();
    let mut buf = [0u8; 16];
    let n = client.read(&mut buf).expect("应读到 EOF");
    assert_eq!(n, 0, "服务端应在截止时间后关闭连接");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "握手绝对截止没有生效：实际 {:?}",
        started.elapsed()
    );
    let result = server.join().expect("server 线程");
    assert!(result.is_ok(), "截止超时应正常关闭而不是报错：{result:?}");
    assert!(
        f.app.tls_handshake_timeouts.load(Ordering::SeqCst) >= 1,
        "握手超时计数必须递增（诊断用）"
    );
}

/// P3：主动交卷后切屏上报必须 401（旧实现只冻结计数、仍回 200，与注释不符）。
#[test]
fn web_event_is_401_after_voluntary_submit() {
    let f = Fixture::new("web-event-sealed");
    let token = f.login_ok(STUDENT);
    assert_status(&f.submit(&token), 200, "交卷应成功");
    let resp = f.web_event(&token, "blur");
    assert_status(&resp, 401, "交卷后切屏上报应 401");
}

/// P3：交卷后 `sealed` 必须**落盘并随重登恢复**——只恢复 submitted 时，新会话仍能用
/// `/api/time` 到 cookie TTL。
#[test]
fn relogin_after_voluntary_submit_stays_sealed() {
    let f = Fixture::new("sealed-relogin");
    let token = f.login_ok(STUDENT);
    assert_status(&f.save(&token, "q-single", "B"), 200, "保存应成功");
    assert_status(&f.submit(&token), 200, "交卷应成功");

    let relogin = f.login(STUDENT);
    assert_status(&relogin, 200, "重登本身应成功（学生要看「已交卷」页）");
    let token2 = token_from_cookie(&relogin);
    for path in ["/api/time", "/api/paper"] {
        let resp = f.route(&get_csrf(path, peer(1)).token(&token2));
        assert_status(
            &resp,
            401,
            &format!("交卷后重登，{path} 必须 401（sealed 已落盘恢复）"),
        );
    }
    let event = f.web_event(&token2, "blur");
    assert_status(&event, 401, "交卷后重登，切屏上报也必须 401");
}

/// 反向：监考强制收卷**不**吊销会话，学生要靠 `/api/time` 发现「已被收卷」。
///
/// 单独一条用例：`Fixture` 持有全局串行锁，同一个用例里建两个 fixture 会自锁。
#[test]
fn monitor_collect_does_not_seal_session() {
    let forced = Fixture::new("forced-collect-not-sealed");
    let token = forced.login_ok(STUDENT);
    assert_status(
        &forced.monitor_post("/api/monitor/collect", json!({"student_id": STUDENT})),
        200,
        "监考收卷应成功",
    );
    let time = forced.route(&get_csrf("/api/time", peer(1)).token(&token));
    assert_status(&time, 200, "监考收卷后 /api/time 必须仍可用");
    assert_eq!(
        json_body(&time)["submitted"],
        json!(true),
        "学生应能从 /api/time 看到「已被收卷」"
    );
}

/// P3：终止原因必须有服务端长度上限，且不落盘被拒绝的操作；控制字符同样拒绝。
#[test]
fn block_reason_is_length_limited_server_side() {
    let f = Fixture::new("block-reason-limit");
    let _token = f.login_ok(STUDENT);
    let too_long = "x".repeat(41);
    let resp = f.monitor_post(
        "/api/monitor/block",
        json!({"student_id": STUDENT, "reason": too_long}),
    );
    assert_status(&resp, 400, "超过 40 字符的终止原因必须 400");
    assert!(
        err_msg(&resp).contains("40"),
        "文案要说明上限：{}",
        err_msg(&resp)
    );
    let blocked_path = f.app.answers_dir.join("blocked.json");
    assert!(!blocked_path.exists(), "被拒绝的终止不得写 blocked.json");

    let control = f.monitor_post(
        "/api/monitor/block",
        json!({"student_id": STUDENT, "reason": "换人\n冒充"}),
    );
    assert_status(&control, 400, "含换行等控制字符的原因必须 400");

    let ok = f.monitor_post(
        "/api/monitor/block",
        json!({"student_id": STUDENT, "reason": "换人作答"}),
    );
    assert_status(&ok, 200, "正常长度的原因应成功");
    let text = std::fs::read_to_string(&blocked_path).expect("blocked.json 应落盘");
    assert!(text.contains("换人作答"), "原因应落盘：{text}");
}

/// P3：并发终止/解除不得互相覆盖——`save_blocked` 的「快照 + 写盘」必须串行，
/// 且临时文件名唯一（旧实现固定 `blocked.json.tmp`）。
#[test]
fn concurrent_block_writes_persist_every_entry() {
    let f = Fixture::new("blocked-concurrent");
    let _main = f.login_ok(STUDENT);
    f.insert_fake_student("tok-a", 1001);
    f.insert_fake_student("tok-b", 1002);
    f.insert_fake_student("tok-c", 1003);
    let app = Arc::clone(&f.app);
    let mut requests = Vec::new();
    for student in [1001u64, 1002, 1003] {
        let mut req = post_json(
            "/api/monitor/block",
            json!({"student_id": student, "reason": "并发终止"}),
            peer(1),
        )
        .csrf();
        req.headers
            .insert("x-monitor-token".into(), f.app.monitor_token.clone());
        requests.push(req);
    }
    let mut handles = Vec::new();
    for req in requests {
        let app = Arc::clone(&app);
        handles.push(std::thread::spawn(move || route(&app, &req)));
    }
    for handle in handles {
        let resp = handle.join().expect("并发终止线程");
        assert_status(&resp, 200, "并发终止应成功");
    }
    let text = std::fs::read_to_string(f.app.answers_dir.join("blocked.json"))
        .expect("blocked.json 应存在");
    let parsed: HashMap<String, Value> =
        serde_json::from_str(&text).expect("blocked.json 应是 JSON 对象");
    for student in ["1001", "1002", "1003"] {
        assert!(
            parsed.contains_key(student),
            "并发写后缺少学号 {student}（旧实现整表快照互相覆盖）：{text}"
        );
    }
}

/// P3：长期运行的内存表必须按会话生命周期清理（旧实现只清了限速表）。
#[test]
fn prune_memory_tables_keeps_active_and_drops_finished() {
    let f = Fixture::new("prune-memory");
    let _token = f.login_ok(STUDENT);
    let now = f.app.now();
    let windows = f.app.windows.clone();
    {
        let mut state = f.app.lock_state();
        // 场次窗口开着 → 重登继承有意义，必须保留。
        state
            .switch_totals
            .insert((STUDENT, SESSION_ID), (4, now - 100_000));
        // 场次已结束（不在 windows）且最后计数在 TTL 之前 → 清。
        state.switch_totals.insert((999, 99), (4, now - 100_000));
        state.first_login_at.insert(STUDENT, now - 100_000);
        state.first_login_at.insert(999, now);
        prune_memory_tables(&mut state, now, &windows);
        assert!(
            state.switch_totals.contains_key(&(STUDENT, SESSION_ID)),
            "场次窗口开着的切屏累计必须保留（重登不清零）"
        );
        assert!(
            !state.switch_totals.contains_key(&(999, 99)),
            "场次已结束且超 TTL 的切屏累计应清理"
        );
        assert!(
            state.first_login_at.contains_key(&STUDENT),
            "有活动会话的学号应保留首次登录时刻"
        );
        assert!(
            !state.first_login_at.contains_key(&999),
            "没有活动会话的学号应清理"
        );
    }
    // `persist_seqs` 同批清理（App 级表）。
    {
        let mut seqs = f.app.persist_seqs.lock().unwrap();
        seqs.insert((STUDENT, SESSION_ID), 7);
        seqs.insert((999, 99), 7);
    }
    let (active, pending) = {
        let state = f.app.lock_state();
        (
            state
                .students
                .values()
                .map(|st| (st.student_id, st.session_id))
                .collect::<HashSet<_>>(),
            state.pending_seal.clone(),
        )
    };
    prune_persist_seqs(&f.app, &active, &pending);
    let seqs = f.app.persist_seqs.lock().unwrap();
    assert!(seqs.contains_key(&(STUDENT, SESSION_ID)));
    assert!(!seqs.contains_key(&(999, 99)));
}

/// P3：改错题输入 ≤1 MiB，但落盘编码后超过 1 MiB → 必须 413（口径按编码后字节）。
#[test]
fn fix_answer_encoded_size_expansion_is_rejected() {
    let f = Fixture::with_long_fix_question("fix-encoded-size");
    let token = f.login_ok(STUDENT);
    // 255 行（≤ 行数上限）× 约 4 KiB / 行：输入字节刚好 < 1 MiB，
    // 但 `[{"line":..,"answer":..}]` 的固定开销让编码后超过 1 MiB。
    let per_line = 4103usize;
    let mut value = String::with_capacity(1_048_000);
    for line in 1..=255usize {
        let answer_len = if line == 1 { per_line + 145 } else { per_line };
        value.push_str(&format!("{line} {}\n", "x".repeat(answer_len)));
    }
    value.pop(); // 去掉最后一个换行
    assert!(
        value.len() <= MAX_ANSWER_BYTES,
        "测试输入必须 ≤ 输入上限：{}",
        value.len()
    );
    let resp = f.save(&token, "q-fix-long", &value);
    assert_status(&resp, 413, "编码后超过 1 MiB 的改错答案必须 413");
    assert!(
        err_msg(&resp).contains("编码后"),
        "错误要说明是「编码后」超限：{}",
        err_msg(&resp)
    );
}
