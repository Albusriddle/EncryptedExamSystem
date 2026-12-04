#!/usr/bin/env bash
# 网页考试端到端冒烟：打包 → 启动 exam-server → 登录/取卷/作答/交卷 → 校验 .eea
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
# 与 smoke-tls-cert / smoke-monitor 同口径：CI 的 release-preflight job 用
# `--target x86_64-unknown-linux-gnu` 构建，产物在 target/<triple>/release，
# 只认 target/release 会让门禁在 CI 上误报「缺少 exam-builder」。
if [ -z "${BIN:-}" ]; then
  for cand in "$ROOT/target/release" "$ROOT"/target/*/release; do
    if [ -x "$cand/exam-server" ] || [ -x "$cand/exam-server.exe" ]; then
      BIN=$cand
      break
    fi
  done
fi
BIN=${BIN:-$ROOT/target/release}
EXE=""
[ -f "$BIN/exam-server.exe" ] && EXE=".exe"
BUILDER="$BIN/exam-builder$EXE"; CLIENT="$BIN/exam-client$EXE"; SERVER="$BIN/exam-server$EXE"
WORK="target/web-smoke"
rm -rf "$WORK"
mkdir -p "$WORK"
# 挑一个**真的能跑**的解释器：Windows 上 `python3` 可能指向应用商店占位程序，
# 一执行就失败（退出码 49），会让冒烟在莫名其妙的「python 没输出」上报错。
pick_python() {
  local cand
  for cand in python3 python; do
    if command -v "$cand" >/dev/null 2>&1 \
      && "$cand" -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' >/dev/null 2>&1; then
      echo "$cand"
      return 0
    fi
  done
  return 1
}
PY="$(pick_python)" || { echo "缺少可用的 Python 3.11+（脚本用了 datetime.UTC）"; exit 2; }
PORT="${EES_WEB_PORT:-$($PY -c "import socket;s=socket.socket();s.bind(('',0));print(s.getsockname()[1]);s.close()")}"
PID=""
cleanup() { [ -n "$PID" ] && kill "$PID" 2>/dev/null || true; }  # 保留 $WORK 便于失败排查
trap cleanup EXIT

[ -x "$BUILDER" ] || { echo "缺少 $BIN/exam-builder（先 cargo build --release -p builder）"; exit 1; }
[ -x "$CLIENT" ] || { echo "缺少 $BIN/exam-client"; exit 1; }
[ -x "$SERVER" ] || { echo "缺少 $BIN/exam-server"; exit 1; }

MASTER=$("$BUILDER" keygen 2>/dev/null)
START=$($PY -c "import datetime;print((datetime.datetime.now(datetime.UTC)-datetime.timedelta(minutes=30)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
END=$($PY -c "import datetime;print((datetime.datetime.now(datetime.UTC)+datetime.timedelta(hours=2)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
cat > "$WORK/live.json" <<JSON
{"version":2,"salt":"00112233445566778899aabbccddeeff","sessions":[
 {"session_id":1,"start":"$START","end":"$END","students":[2021001],
  "exams":[{"file":"demo/math.json","pick":3}]}]}
JSON

EXAM_MASTER=$MASTER "$BUILDER" build \
  --manifest "$WORK/live.json" --banks "$ROOT/banks" \
  --stub "$CLIENT" --out "$WORK/pkg" \
  --emit-keyfile "$WORK/key.txt" >/dev/null 2>&1

# 走 HTTPS（自签）：这条冒烟同时验证「自动生成证书 → 握手 → 登录/作答/交卷」。
# --http-redirect-port 0：不占用 8080，冒烟不需要跳转端口。
"$SERVER" --package "$WORK/pkg" --keyfile "$WORK/key.txt" \
  --bind 0.0.0.0 --port "$PORT" --answers-dir "$WORK/answers" \
  --tls auto --http-redirect-port 0 >"$WORK/server.log" 2>&1 &
PID=$!

# 启动时先做一次网络时间校验（默认 warn 档，无外网时最多等约 6 秒），
# 所以就绪等待要给到 20 秒；上界放宽后仍用轮询，通了就立刻继续。
for _ in $(seq 1 80); do
  curl -sS -k -o /dev/null "https://127.0.0.1:$PORT/" && break
  sleep 0.25
done
# 这一行是 v1.4.3 新增的启动结论，缺失说明时间校验被绕过或日志被改坏。
grep -q "时间校验：" "$WORK/server.log" || { cat "$WORK/server.log"; echo "启动日志缺少时间校验结论"; exit 1; }

# v1.10.3 事故回归：横幅必须通告一个**学生能访问**的地址。
# 事故根因是探测失败时静默回退 127.0.0.1，老师照着发给学生 → 学生连的是自己的机器。
# 所以这里不再只用 127.0.0.1 自测，而是解析横幅、断言主机不是回环，并用该主机跑完整链路。
BASE_URL=$($PY - "$WORK/server.log" <<'PYB'
import re
import sys

text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
match = re.search(r"考试服务已启动：(\S+)", text)
print(match.group(1).rstrip("/") if match else "")
PYB
)
[ -n "$BASE_URL" ] || { cat "$WORK/server.log"; echo "启动日志里没有「考试服务已启动：<url>」"; exit 1; }
BANNER_HOST=$($PY -c 'import sys, urllib.parse as u; print(u.urlparse(sys.argv[1]).hostname or "")' "$BASE_URL")
case "$BANNER_HOST" in
  ""|127.0.0.1|localhost|::1|"[::1]")
    cat "$WORK/server.log"
    echo "✗ 横幅通告地址是回环（${BANNER_HOST:-无}）：学生拿到的地址会连到自己的机器。"
    echo "  这台机器没有非回环网卡时无法做本机冒烟；CI/教师机应当有。"
    exit 1
    ;;
esac
echo "通告地址：$BASE_URL（主机 $BANNER_HOST）"
# 用通告主机（而不是 127.0.0.1）请求：本机访问自己的网卡地址即可，不需要第二台设备。
# 前端资源要带 samples 渲染：题库字段 v1.9 起支持输入/输出示例，网页端必须能显示，
# 否则同一份题库在桌面端/网页端表现不一致。
curl -sS -k "$BASE_URL/assets/app.js" -o "$WORK/app.js" \
  || { echo "拉取 app.js 失败"; exit 1; }
grep -q "renderSamples" "$WORK/app.js" || { echo "app.js 缺少 renderSamples"; exit 1; }
grep -q "qid.className = 'qid'" "$WORK/app.js" || { echo "app.js 缺少题号旁题库编号"; exit 1; }
grep -q "displayId(item.id)" "$WORK/app.js" || { echo "app.js 未使用 displayId"; exit 1; }
grep -q "doneTitle" "$WORK/app.js" || { echo "app.js 缺少终止/结束标题"; exit 1; }
grep -q "pollServer" "$WORK/app.js" || { echo "app.js 缺少服务端状态轮询"; exit 1; }
curl -sS -k "$BASE_URL/assets/app.css" -o "$WORK/app.css" \
  || { echo "拉取 app.css 失败"; exit 1; }
grep -q "sample-box" "$WORK/app.css" || { echo "app.css 缺少 sample-box 样式"; exit 1; }
grep -q "\.qid" "$WORK/app.css" || { echo "app.css 缺少 .qid 样式"; exit 1; }
grep -q "CodeMirror-gutters" "$WORK/app.css" || { echo "app.css 缺少 CodeMirror 行号样式"; exit 1; }
grep -q "prefers-color-scheme: dark" "$WORK/app.css" || { echo "app.css 缺少深色主题"; exit 1; }
# v1.13.4 行为契约（与服务端/前端单测互补：这里盯「服务端真的下发了新前端」）：
grep -q "structured-row" "$WORK/app.js" || { echo "app.js 缺少填空/改错结构化输入"; exit 1; }
grep -q "answerFormatProblems" "$WORK/app.js" || { echo "app.js 缺少提交前格式校验"; exit 1; }
grep -q "inQuestionArea" "$WORK/app.js" || { echo "app.js 缺少复制拦截作用域判定"; exit 1; }
grep -q "auto ? 'time' : 'submit'" "$WORK/app.js" || { echo "app.js 到点自动交卷未使用「考试已结束」终态"; exit 1; }
grep -q "题目内容不可复制" "$WORK/app.js" || { echo "app.js 缺少题目区复制提示文案"; exit 1; }
curl -sS -k "$BASE_URL/assets/monitor.js" -o "$WORK/monitor.js" \
  || { echo "拉取 monitor.js 失败"; exit 1; }
grep -q "blockedReasonText" "$WORK/monitor.js" || { echo "monitor.js 未兼容 blocked_reason 对象"; exit 1; }
grep -q "isBlockedRow" "$WORK/monitor.js" || { echo "monitor.js 缺少被终止行的「解除」入口"; exit 1; }
grep -q "data.persisted === false" "$WORK/monitor.js" || { echo "monitor.js 未提示 persisted=false"; exit 1; }
grep -q "confirmCancel" "$WORK/monitor.js" || { echo "monitor.js 未绑定确认框取消按钮"; exit 1; }
# -k：自签证书；冒烟不校验证书（证书正确性由 Rust 的 TLS 用例覆盖）。
C="curl -sS -k -H Content-Type:application/json -H X-EES-CSRF:1"
# 响应先落文件再 grep：`curl | grep -q` 在 pipefail 下会假失败——grep 一匹配就退出，
# curl 写后续字节触发 EPIPE，整条管道返回非 0。响应体目前很小不会触发，但一旦变大
# 就会变成偶发红灯；仓库在 verify-embed.sh 里已经踩过并改成两段式。
$C -c "$WORK/c.txt" -d '{"student_id":2021001,"pin":null}' \
  "$BASE_URL/api/login" -o "$WORK/login.json" \
  || { cat "$WORK/server.log"; echo "登录请求本身失败（curl 非零退出，服务端日志见上）"; exit 1; }
grep -q '"ok":true' "$WORK/login.json" \
  || { cat "$WORK/server.log"; echo "登录失败：$(cat "$WORK/login.json")"; exit 1; }
# 切屏上报（v1.11.1 起学生事件接口要求 cookie + X-EES-CSRF）：登录后上报一次 blur，
# 服务端按学生累计，响应里 switches 必须 ≥ 1。
$C -b "$WORK/c.txt" -X POST -d '{"kind":"blur"}' "$BASE_URL/api/monitor/event" \
  -o "$WORK/event.json" \
  || { cat "$WORK/server.log"; echo "切屏上报请求本身失败（curl 非零退出）"; exit 1; }
"$PY" - "$WORK/event.json" <<'PYE' || { echo "切屏上报响应异常：$(cat "$WORK/event.json")"; exit 1; }
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
assert d.get("ok") is True, d
assert d.get("switches", 0) >= 1, d
PYE
# 带监考令牌读 stats：同一学生在监考页的「切屏」列必须 ≥ 1（e2e 打通学生上报→监考展示）。
TOKEN=$(tr -d '\r\n' < "$WORK/answers/monitor.token")
curl -sS -k -H "X-Monitor-Token: $TOKEN" "$BASE_URL/api/monitor/stats" \
  -o "$WORK/stats.json" \
  || { cat "$WORK/server.log"; echo "读取监考统计失败"; exit 1; }
"$PY" - "$WORK/stats.json" <<'PYS' || { echo "监考统计里该生切屏数异常：$(cat "$WORK/stats.json")"; exit 1; }
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
row = next(r for r in d["students"] if r["id"] == 2021001)
assert row["switches"] >= 1, row
PYS
$C -b "$WORK/c.txt" "$BASE_URL/api/paper" -o "$WORK/paper.json" \
  || { cat "$WORK/server.log"; echo "取卷请求本身失败（curl 非零退出）"; exit 1; }
QID=$($PY -c "import json,sys;d=json.load(open('$WORK/paper.json',encoding='utf-8'));print(d['paper']['sections'][0]['items'][0]['id'])")
$C -b "$WORK/c.txt" -X PUT -d "{\"qid\":\"$QID\",\"value\":\"B\"}" \
  "$BASE_URL/api/answer" -o "$WORK/answer.json" \
  || { cat "$WORK/server.log"; echo "保存请求本身失败（curl 非零退出）"; exit 1; }
grep -q '"ok":true' "$WORK/answer.json" \
  || { echo "保存答案失败：$(cat "$WORK/answer.json")"; exit 1; }
$C -b "$WORK/c.txt" -X POST -d '{}' "$BASE_URL/api/submit" -o "$WORK/submit.json" \
  || { cat "$WORK/server.log"; echo "交卷请求本身失败（curl 非零退出）"; exit 1; }
grep -q '"ok":true' "$WORK/submit.json" \
  || { echo "交卷失败：$(cat "$WORK/submit.json")"; exit 1; }
# v1.13.4（P3-02）：默认「仅教师可查看原卷」策略下，学生主动交卷后会话必须立即失效——
# 旧实现只是清浏览器 cookie，服务端 token 还能调 /api/time 到 2 小时。
CODE=$(curl -sS -k -o "$WORK/after-paper.json" -w '%{http_code}' -b "$WORK/c.txt" \
  -H "X-EES-CSRF: 1" "$BASE_URL/api/paper")
[ "$CODE" = "401" ] || { echo "交卷后 /api/paper 应 401（会话失效），实际 $CODE：$(cat "$WORK/after-paper.json")"; exit 1; }
CODE=$(curl -sS -k -o /dev/null -w '%{http_code}' -b "$WORK/c.txt" \
  -H "X-EES-CSRF: 1" "$BASE_URL/api/time")
[ "$CODE" = "401" ] || { echo "交卷后 /api/time 应 401（会话失效），实际 $CODE"; exit 1; }
ls "$WORK/answers"/*.eea >/dev/null
EXAM_MASTER=$MASTER "$BUILDER" verify-answer-sheet "$WORK"/answers/*.eea \
  --package "$WORK/pkg" >"$WORK/verify.log" 2>&1
grep -q "结构 ✓" "$WORK/verify.log"
# 服务端收据（v1.12.0）：封存时应写 receipts.jsonl；用 verify-receipts 做全量校验
# （链完整 + 文件 sha256 一致 + 与包绑定一致）。这条 e2e 把「收据真的生成且可验」钉住。
[ -f "$WORK/answers/receipts.jsonl" ] || { cat "$WORK/server.log"; echo "缺少 receipts.jsonl"; exit 1; }
EXAM_MASTER=$MASTER "$BUILDER" verify-receipts --answers-dir "$WORK/answers" \
  --package "$WORK/pkg" >"$WORK/receipts.log" 2>&1
grep -q "结论：✓ 通过" "$WORK/receipts.log" || {
  cat "$WORK/receipts.log"; echo "服务端收据校验失败"; exit 1; }
echo "✓ 网页考试冒烟通过"
