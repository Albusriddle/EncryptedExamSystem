#!/usr/bin/env bash
# 密钥嵌入端到端验收。
#
# 验证两条路径：
#   1. 未嵌入（开发模式）：必须显式提供 master
#   2. 已嵌入（发布模式）：不带任何密钥即可解锁
#
# 用法：在仓库根目录执行  bash scripts/verify-embed.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
source "$ROOT/scripts/lib.sh"

# 注意：不要用 /tmp —— 本项目的 Windows 环境下 /tmp 写入会失败。
TMP="$ROOT/.verify-tmp"
rm -rf "$TMP"; mkdir -p "$TMP"
trap 'rm -rf "$TMP"' EXIT

PASS=0
fail() { echo "  ✗ $1"; exit 1; }
ok()   { echo "  ✓ $1"; PASS=$((PASS + 1)); }

echo "== 构建 =="
# 构建输出先落文件再判断：原来写成 `cargo build … | grep … || true`，`|| true` 把
# 编译失败整个吞掉——只要 target/release 里还留着上一次的产物，后面照样全绿。
# 这是提交前必跑的关卡（AGENTS §2），不能自欺。
cargo build --release -p client -p builder > "$TMP/build-main.log" 2>&1 || {
  # 失败时把日志留到 target/ 并直接打尾部：脚本退出会清掉 $TMP，
  # 只写「见 .verify-tmp/…」等于让人看一个已经不存在的文件。
  mkdir -p "$ROOT/target" 2>/dev/null || true
  if cp "$TMP/build-main.log" "$ROOT/target/verify-embed-build.log" 2>/dev/null; then
    tail -40 "$TMP/build-main.log" >&2
    fail "cargo build 失败（完整日志：target/verify-embed-build.log）"
  fi
  # 连日志都拷不出来（target/ 不可写）：多打一些，因为 $TMP 马上会被 trap 删掉。
  tail -80 "$TMP/build-main.log" >&2
  fail "cargo build 失败（target/ 不可写，日志只保留在上面这些输出里）"
}

# 产物定位必须放在构建**之后**（2026-12 审阅 P2）：旧版在构建前就断言
# `target/release/exam-client` 存在，如果调用方用 `cargo build --target <triple>`
# 构建（release.yml / CI 的 release-preflight 就是），构建前两种布局都可能没有，
# 脚本会先报「请先 cargo build」——而它自己马上就会构建。
# 现在统一用 scripts/lib.sh 的 find_release_bin 认两种布局；若环境设置了
# CARGO_BUILD_TARGET，cargo 会把产物写进 target/<triple>/release，同样能找到。
# 可执行文件后缀按实际产物判断（早期版本硬编码 .exe，ubuntu 上直接找不到）。
EXE=""
if find_release_bin "exam-builder.exe" >/dev/null; then EXE=".exe"; fi
BUILDER="$(find_release_bin "exam-builder$EXE" || true)"
CLIENT="$(find_release_bin "exam-client$EXE" || true)"
[ -n "$BUILDER" ] || {
  echo "  ✗ 构建成功但找不到 exam-builder$EXE（target/release 与 target/<triple>/release 都没有）"
  exit 1
}
[ -n "$CLIENT" ] || {
  echo "  ✗ 构建成功但找不到 exam-client$EXE（target/release 与 target/<triple>/release 都没有）"
  exit 1
}
grep -E "warning: client@|Finished" "$TMP/build-main.log" || true
# 不再额外 ok 一行：本脚本末尾会打印实际通过的 ok 项数（`✓ …（N 项）`），
# 文档里的「verify-embed N 项」以脚本末行为准——不要在这里写死数字
# （AGENTS §7：注释里不要写会过期的数字）。

echo
echo "== 负向用例：EXAM_KEYFILE 内容非法时必须构建失败 =="
# 为什么必须失败：v1.4.8 之前这里只是 `cargo:warning`，于是会静默产出
# 「未嵌密钥」的学生端——包交给学生后才发现要 master，属于交付事故。
printf 'zz%.0s' $(seq 1 32) > "$TMP/bad-key.txt"   # 64 个字符，但含非 hex
touch crates/client/build.rs                        # 保证 build.rs 一定重跑
if EXAM_KEYFILE="$TMP/bad-key.txt" cargo build --release -p client \
    > "$TMP/build-bad.log" 2>&1; then
  fail "EXAM_KEYFILE 含非 hex 字符时构建竟然成功（会产出未嵌密钥的客户端）"
fi
grep -q "EXAM_KEYFILE" "$TMP/build-bad.log" \
  || fail "构建确实失败了，但错误信息没提到 EXAM_KEYFILE（见 $TMP/build-bad.log）"

MASTER="$("$BUILDER" keygen 2>/dev/null)"
[ "${#MASTER}" -eq 64 ] || fail "keygen 输出长度不是 64"

# 动态时间窗：写死日期会在日期过后永久失败
NS=$(date -u -d '1 hour ago' +%Y-%m-%dT%H:%M:%SZ)
NE=$(date -u -d '1 hour'     +%Y-%m-%dT%H:%M:%SZ)
cat > "$TMP/live.json" <<JSON
{
  "version": 2,
  "salt": "00112233445566778899aabbccddeeff",
  "sessions": [{
    "session_id": 1,
    "start": "$NS", "end": "$NE",
    "students": [2021001, 2021002],
    "exams": [{ "file": "demo/math.json", "pick": 2 }]
  }]
}
JSON

echo
echo "== 路径 0：默认打包（包内嵌密钥，学生零配置）=="
# 这是**最重要的一条**：教师没有 Rust 工具链，必须能在不重编译 client 的
# 前提下产出学生双击可用的包。若这条失败，整个产品交付不出去。
# 主密钥只走环境变量：命令行参数会出现在进程列表里（AGENTS §5）。
EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
  --stub "$CLIENT" --out "$TMP/zero_conf.exe" 2>&1 \
  | grep -c "已内嵌密钥" >/dev/null || fail "默认打包未内嵌密钥"
ok "默认打包已内嵌密钥"

if "$TMP/zero_conf.exe" --student 2021001 --package "$TMP/zero_conf.exe" \
    | grep -c "解锁成功" >/dev/null; then
  ok "学生不带任何密钥即可解锁"
else
  fail "默认包无法零配置解锁（教师将无法交付）"
fi

"$TMP/zero_conf.exe" --student 2021001 --package "$TMP/zero_conf.exe" \
  | grep -c "正式（密钥随包分发）" >/dev/null || fail "模式显示不正确"
ok "模式显示为正式分发"

if "$TMP/zero_conf.exe" --student 9999999 --package "$TMP/zero_conf.exe" >/dev/null 2>&1; then
  fail "默认包中来宾学号竟然解锁成功"
fi
ok "名单外学生被拒绝"

echo
echo "== 路径 1：显式 --no-embed-key（调试模式）=="
EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
  --stub "$CLIENT" --out "$TMP/dev.exe" --no-embed-key >/dev/null 2>&1

if "$TMP/dev.exe" --student 2021001 --package "$TMP/dev.exe" >/dev/null 2>&1; then
  fail "未嵌入时竟然不需要 master"
fi
ok "不带 master 时正确报错"

EXAM_MASTER="$MASTER" "$TMP/dev.exe" --student 2021001 --package "$TMP/dev.exe" \
  | grep -c "解锁成功" >/dev/null || fail "带 master 时未能解锁"
ok "带 master 可解锁"

echo
echo "== 路径 2：已嵌入（发布模式）=="
EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
  --stub "$CLIENT" --out "$TMP/ignored.exe" \
  --emit-keyfile "$TMP/kf.txt" >/dev/null 2>&1
[ "$(wc -c < "$TMP/kf.txt")" -eq 64 ] || fail "keyfile 长度不是 64"

# cargo 的已知限制：`rerun-if-env-changed` 只在值**变化**时触发，
# 若上次构建没有设置该变量，这次设置后 cargo 仍可能判定"无需重编"，
# 于是 build.rs 不跑、警告也不打印，这里的 grep 就会误报失败。
# 显式 touch build.rs，保证它一定重跑。
touch crates/client/build.rs
# 输出先落文件再 grep：`cargo ... | grep -q` 在 pipefail 下会误报——
# grep 一匹配就退出，cargo 后续输出触发 EPIPE 被杀，管道返回非 0。
EXAM_KEYFILE="$TMP/kf.txt" cargo build --release -p client > "$TMP/build.log" 2>&1 \
  || fail "带 EXAM_KEYFILE 的构建失败（见 $TMP/build.log）"
grep -q "已嵌入 K_manifest" "$TMP/build.log" \
  || fail "build.rs 未识别 EXAM_KEYFILE（见 $TMP/build.log）"
ok "build.rs 已嵌入密钥"

echo
echo "== 负向用例：带 UTF-8 BOM 的 keyfile 必须仍能嵌入 =="
# 记事本另存为 UTF-8 会加 BOM；`trim()` 不裁 BOM，v1.4.8 之前因此整包退化成
# 开发模式。这条用例把「剥 BOM」钉住：既不能失败，也必须真的嵌入。
printf '\xef\xbb\xbf' > "$TMP/kf-bom.txt"
cat "$TMP/kf.txt" >> "$TMP/kf-bom.txt"
touch crates/client/build.rs
EXAM_KEYFILE="$TMP/kf-bom.txt" cargo build --release -p client > "$TMP/build-bom.log" 2>&1 \
  || fail "带 UTF-8 BOM 的 keyfile 构建失败（记事本另存后就会这样）"
grep -q "已嵌入 K_manifest" "$TMP/build-bom.log" \
  || fail "带 BOM 时 build.rs 未识别 keyfile（见 $TMP/build-bom.log）"

cp "$CLIENT" "$TMP/stub_emb.exe"
# 这里故意用「编译期内嵌 K_manifest」的 client 当 stub：S-P2-2 起 builder 默认
# **拒绝**内嵌 stub（防止把真实 K_manifest 打进公开包）；本例是同一把密钥的合法
# 路径，必须显式 `--allow-embedded-stub` 放行——否则这条能力回归用例会被误杀。
if ! EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
    --stub "$TMP/stub_emb.exe" --out "$TMP/student.exe" --allow-embedded-stub \
    > "$TMP/build-embedded-stub.log" 2>&1; then
  tail -20 "$TMP/build-embedded-stub.log" >&2
  fail "用编译期内嵌 client 打包失败（同一把密钥的合法路径，应可用 --allow-embedded-stub 放行）"
fi

"$TMP/student.exe" --student 2021001 --package "$TMP/student.exe" \
  | grep -c "解锁成功" >/dev/null || fail "嵌入后仍无法免密解锁"
ok "学生无需任何密钥即可解锁"

if "$TMP/student.exe" --student 9999999 --package "$TMP/student.exe" >/dev/null 2>&1; then
  fail "名单外学生竟然解锁成功"
fi
ok "名单外学生被拒绝"

echo
echo "== 安全验收 =="
if grep -aq "$MASTER" "$TMP/student.exe"; then fail "exe 中出现 master 明文"; fi
ok "搜不到 master 明文"

if grep -aq "$(cat "$TMP/kf.txt")" "$TMP/student.exe"; then
  fail "exe 中出现 K_manifest 明文（分片混淆失效）"
fi
ok "搜不到 K_manifest 明文"

if grep -aq "2021001" "$TMP/student.exe"; then fail "exe 中出现学号明文"; fi
ok "搜不到学号明文"

echo
echo "== 一致性校验（包内密钥优先，环境变量残留只警告）=="
# 语义（2026-12 审阅 P2 修正）：包内已内嵌 K_manifest 时，学生根本不需要 master。
#   - EXAM_MASTER 是**环境变量**，机房镜像/上一位考生可能残留另一把 key：为此硬失败
#     等于「考场里双击打不开卷」，所以只警告并忽略，本次解锁用包内密钥；
#   - 显式 --master-file 是教师的明确意图：不一致必须硬失败（不能静默忽略）。
# 两条都必须钉住，否则「残留环境变量」与「教师传错 key」两类事故都会被放过去。
EXAM_MASTER="$MASTER" "$TMP/student.exe" --student 2021001 --package "$TMP/student.exe" \
  | grep -c "解锁成功" >/dev/null || fail "嵌入版传入一致的 master 时应当通过"
ok "显式 master 与嵌入值一致时通过"

WRONG="$(printf 'ab%.0s' $(seq 1 32))"
WRONG_OUT="$TMP/wrong-master-out.log"
set +e
EXAM_MASTER="$WRONG" "$TMP/student.exe" --student 2021001 --package "$TMP/student.exe" \
  > "$WRONG_OUT" 2>&1
wrong_env_rc=$?
set -e
if [ "$wrong_env_rc" -ne 0 ]; then
  tail -10 "$WRONG_OUT" >&2
  fail "残留的不一致 EXAM_MASTER 不应导致启动失败（应警告并忽略；exit=$wrong_env_rc）"
fi
grep -q "解锁成功" "$WRONG_OUT" \
  || fail "残留的不一致 EXAM_MASTER 不应阻止解锁（包内密钥应优先）"
grep -q "EXAM_MASTER" "$WRONG_OUT" \
  || fail "忽略不一致的 EXAM_MASTER 时必须警告（否则教师无从解释为什么行为变了）"
printf '%s' "$WRONG" > "$TMP/wrong-master.txt"
if "$TMP/student.exe" --student 2021001 --package "$TMP/student.exe" \
     --master-file "$TMP/wrong-master.txt" >/dev/null 2>&1; then
  fail "显式 --master-file 与包内密钥不一致时必须失败（明确意图必须暴露）"
fi
ok "不一致的 EXAM_MASTER 只警告并忽略；显式 --master-file 不一致时被拒绝"

# 还原未嵌入状态，避免污染后续构建
cargo build --release -p client >/dev/null 2>&1

echo
echo "== 发布模板状态断言（S-P2-2）=="
# 这一步必须放在「已还原未嵌入状态」之后：发布链（build_exe.py / make-release-zip.sh）
# 会直接复制 target 下的 exam-client 当 stub-template。如果本脚本的中间态（带
# EXAM_KEYFILE 的嵌 k 版）因 Ctrl-C/失败留在这里，打出的 Release 模板会让所有
# 学生包因「编译期嵌入的 K_manifest 与包内嵌的不一致」而解不开；真实 K_manifest
# 还会随公开 Release 泄漏。
# 检查口径与 make-release-zip 共用 scripts/check-release-hygiene.sh：
# 优先用 builder 的结构级检测（`exam-builder check-stub`，0=PLAIN / 2=EMBEDDED /
# 3=无法确认），不可用时回退字节标记扫描。
bash "$ROOT/scripts/check-release-hygiene.sh" --stub-only \
  --builder "$BUILDER" --stub "$CLIENT" > "$TMP/stub-gate.log" 2>&1 || {
  cat "$TMP/stub-gate.log" >&2
  fail "发布用 exam-client 不是 PLAIN 模板（内嵌 K_manifest 或已打包），不能作为发布模板"
}
ok "发布用 client 为 PLAIN（未内嵌 K_manifest、未打包）"

echo
echo "== stub 身份检测（防止拿错二进制当学生端）=="
# v3 起密钥默认写在包里，stub 是否编译期内嵌已不影响学生能否使用；
# 这里改为验证：非本项目的 exe 必须被识别出来。
OUT=$(EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
      --stub "$CLIENT" --out "$TMP/plain.exe" 2>&1)
echo "$OUT" | grep -c "没有密钥状态标记" >/dev/null && fail "本项目的 client 被误判为陌生 stub"
ok "本项目 client 被正确识别"

# 非本项目的 exe 必须提示无标记
printf 'NOT_A_CLIENT' > "$TMP/fake.exe"
OUT=$(EXAM_MASTER="$MASTER" "$BUILDER" build --manifest "$TMP/live.json" --banks banks/ \
      --stub "$TMP/fake.exe" --out "$TMP/fake_out.exe" 2>&1)
echo "$OUT" | grep -c "没有密钥状态标记" >/dev/null || fail "非本项目 exe 未被识别"
ok "非本项目 exe 被正确识别"

# 二进制里两个标记不能同时存在
grep -aq "EXAMKEY:EMBEDDED" "$TMP/stub_emb.exe" || fail "嵌入版缺少 EMBEDDED 标记"
if grep -aq "EXAMKEY:PLAIN" "$TMP/stub_emb.exe"; then
  fail "嵌入版同时含有 PLAIN 标记（状态判定会出错）"
fi
ok "标记互斥"

echo
echo "✓ 密钥嵌入验收全部通过（$PASS 项）"
