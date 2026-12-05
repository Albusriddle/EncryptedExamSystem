#!/usr/bin/env bash
# 监考页冒烟：路由 / 令牌鉴权 / 收卷 / 明文写操作策略 / 弱令牌拒绝。
#
# 为什么需要它：v1.8.0 的监考页只有 Rust 单测与一次性前端桩测试，`scripts/` 与 CI 里
# 没有一个字提到 monitor——路由写错、`include_str!` 路径打错、响应头丢了 `no-store`，
# 门禁都会照样全绿。这里用纯 curl 把「页面能打开、令牌能鉴别、收卷能出卡」钉住。
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=${BIN:-}
if [ -z "$BIN" ]; then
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
SERVER="$BIN/exam-server$EXE"
BUILDER="$BIN/exam-builder$EXE"
CLIENT="$BIN/exam-client$EXE"
PY=${PY:-python3}
# Windows 上 python3 常是应用商店的占位程序：command -v 能找到，但执行返回 49。
# 必须真跑一次解释器，失败就退回 python。
if ! command -v "$PY" >/dev/null 2>&1 || ! "$PY" -c "import sys" >/dev/null 2>&1; then
  PY=python
fi
"$PY" -c "import sys" >/dev/null 2>&1 || { echo "找不到可用的 Python（python3/python）"; exit 1; }

[ -x "$SERVER" ] || { echo "缺少 $SERVER（先 cargo build --release）"; exit 1; }
[ -x "$BUILDER" ] || { echo "缺少 $BUILDER"; exit 1; }
[ -x "$CLIENT" ] || { echo "缺少 $CLIENT"; exit 1; }

WORK="$ROOT/target/monitor-smoke"
rm -rf "$WORK"
mkdir -p "$WORK"

FAIL=0
ok() { echo "  ✓ $1"; }
bad() {
  echo "  ✗ $1"
  FAIL=$((FAIL + 1))
}
free_port() {
  "$PY" - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
}

# 「本应拒绝启动」用例：后台跑 + 20 秒上限 + 超时强制结束。
# 为什么不能前台跑：一旦校验回归、服务端正常启动，前台会一直阻塞到 job 超时
# （preflight/CI 会挂 30 分钟才报错）。与 scripts/smoke-tls-cert.sh 的 run_expect_fail 同模式。
run_expect_fail() {
  local desc=$1 log=$2 want=$3
  shift 3
  "$SERVER" "$@" >"$log" 2>&1 &
  local pid=$!
  local i
  for i in $(seq 1 40); do
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 0.5
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    bad "$desc：应当拒绝启动，却一直在运行（已强制结束，说明校验回归）"
    return
  fi
  wait "$pid" 2>/dev/null
  local code=$?
  if [ "$code" -eq 0 ]; then
    bad "$desc：应当拒绝启动，却返回 0"
    return
  fi
  if grep -q -- "$want" "$log"; then
    ok "$desc：拒绝启动且提示含「$want」"
  else
    bad "$desc：拒绝启动但提示里没有「$want」，实际：$(tail -2 "$log" | tr '\n' ' ')"
  fi
}

# ---------------------------------------------------------------- 准备考试包
MASTER=$("$BUILDER" keygen 2>/dev/null | tr -d '\r\n')
[ "${#MASTER}" -eq 64 ] || { echo "keygen 输出异常"; exit 1; }
START=$("$PY" -c "import datetime;print((datetime.datetime.now(datetime.UTC)-datetime.timedelta(minutes=30)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
END=$("$PY" -c "import datetime;print((datetime.datetime.now(datetime.UTC)+datetime.timedelta(hours=2)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
cat >"$WORK/live.json" <<JSON
{"version":2,"salt":"00112233445566778899aabbccddeeff","sessions":[
 {"session_id":1,"start":"$START","end":"$END","students":[2021001,2021002],
  "exams":[{"file":"demo/math.json","pick":2}]}]}
JSON
printf '2021001\n2021002\n' >"$WORK/roster.txt"
EXAM_MASTER=$MASTER "$BUILDER" build --manifest "$WORK/live.json" --banks "$ROOT/banks" \
  --stub "$CLIENT" --out "$WORK/pkg" --emit-keyfile "$WORK/key.txt" >"$WORK/build.log" 2>&1 ||
  { echo "打包失败："; tail -3 "$WORK/build.log"; exit 1; }

# ---------------------------------------------------------------- 起服务
PORT=$(free_port)
ANS="$WORK/ans"
"$SERVER" --package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$ANS" \
  --port "$PORT" --http-redirect-port 0 --time-check off --login-rate-limit 0 \
  --tls off --roster "$WORK/roster.txt" >"$WORK/server.log" 2>&1 &
PID=$!
cleanup() {
  kill "$PID" 2>/dev/null
  wait "$PID" 2>/dev/null
}
trap cleanup EXIT

for _ in $(seq 1 60); do
  curl -sS -o /dev/null "http://127.0.0.1:$PORT/monitor" && break
  sleep 0.5
done
grep -q '考试服务已启动' "$WORK/server.log" ||
  { echo "服务未就绪："; tail -5 "$WORK/server.log"; exit 1; }

TOKEN=$(tr -d '\r\n' <"$ANS/monitor.token")
BASE="http://127.0.0.1:$PORT"

echo "监考页冒烟："

# 1) 页面能打开，且不缓存（令牌在 URL 里，缓存一份等于泄漏）
HDR=$(curl -sS -D - -o /dev/null "$BASE/monitor")
echo "$HDR" | grep -qi '^HTTP/1.1 200' && ok "GET /monitor → 200" || bad "GET /monitor 状态异常：$(echo "$HDR" | head -1)"
echo "$HDR" | grep -qi 'Cache-Control: no-store' && ok "页面 no-store" || bad "页面缺 Cache-Control: no-store"

# 2) 没有令牌不能读
CODE=$(curl -sS -o /dev/null -w '%{http_code}' "$BASE/api/monitor/stats")
[ "$CODE" = "401" ] && ok "无令牌 stats → 401" || bad "无令牌 stats 返回 $CODE（应为 401）"

# 3) 有令牌能读，字段齐全
curl -sS -H "X-Monitor-Token: $TOKEN" "$BASE/api/monitor/stats" -o "$WORK/stats.json"
"$PY" - "$WORK/stats.json" <<'PY' && ok "stats 字段齐全（counts/students/roster_known）" || bad "stats 字段缺失（见上）"
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
assert isinstance(d.get("counts"), dict), d
assert isinstance(d.get("students"), list), d
assert "roster_known" in d, d
assert d["counts"].get("roster") == 2, d["counts"]
PY

# 4) 学生登录 + 监考收卷 → 出现 .eea
curl -sS -c "$WORK/c.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' "$BASE/api/login" -o "$WORK/login.json"
# 题号不能写死：抽题是按 (学号,场次,salt) 确定的，硬编码 qid 换个题库就 400。
# /api/paper 自 v1.11.1 起也要求 CSRF 头（否则地址栏直开就能看到整卷 JSON）。
curl -sS -b "$WORK/c.txt" -H 'X-EES-CSRF: 1' "$BASE/api/paper" -o "$WORK/paper.json"
QID=$("$PY" - "$WORK/paper.json" <<'PYQ'
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
print(d["paper"]["sections"][0]["items"][0]["id"])
PYQ
)
CODE=$(curl -sS -b "$WORK/c.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d "{\"qid\":\"$QID\",\"value\":\"hello\"}" -X PUT "$BASE/api/answer" -o /dev/null -w '%{http_code}')
[ "$CODE" = "200" ] && ok "学生保存作答 → 200" || bad "学生保存返回 $CODE"

CODE=$(curl -sS -H "X-Monitor-Token: $TOKEN" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' -X POST "$BASE/api/monitor/collect" -o "$WORK/collect.json" -w '%{http_code}')
[ "$CODE" = "200" ] && ok "监考收卷 → 200" || bad "监考收卷返回 $CODE：$(cat "$WORK/collect.json")"
ls "$ANS"/*.eea >/dev/null 2>&1 && ok "答题卡 .eea 已落盘" || bad "没有生成 .eea"

# 5) 收卷后学生再写必须被拒（封存语义）
CODE=$(curl -sS -b "$WORK/c.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d "{\"qid\":\"$QID\",\"value\":\"late\"}" -X PUT "$BASE/api/answer" -o /dev/null -w '%{http_code}')
[ "$CODE" = "401" ] || [ "$CODE" = "409" ] && ok "收卷后学生再写被拒（$CODE）" || bad "收卷后学生仍能写：$CODE"

# 5b) P1-2：收卷完成后重登，必须仍报告 submitted=true（封存回填生效）。
#     （真正的密封窗口竞态由 Rust 的 seal_hook 用例确定性覆盖；这里钉 e2e 链路。）
curl -sS -c "$WORK/c-relogin.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' "$BASE/api/login" -o /dev/null
curl -sS -b "$WORK/c-relogin.txt" -H 'X-EES-CSRF: 1' "$BASE/api/paper" -o "$WORK/relogin-paper.json"
"$PY" - "$WORK/relogin-paper.json" <<'PYR' && ok "收卷后重登 /api/paper 仍报 submitted=true" || bad "收卷后重登未报已交卷（见上）"
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
assert d.get("submitted") is True, d
PYR

# 6) P1-4：终止 → 表格行 state=blocked（有名单时也必须出现在表格里）→ 解除恢复。
#    监考写操作有 1 s 冷却；本脚本连续发写请求，必须等冷却过去（否则 429 会让断言误判）。
sleep 1.1
curl -sS -c "$WORK/c2.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021002}' "$BASE/api/login" -o /dev/null
CODE=$(curl -sS -H "X-Monitor-Token: $TOKEN" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021002,"reason":"冒烟终止"}' -X POST "$BASE/api/monitor/block" \
  -o "$WORK/block.json" -w '%{http_code}')
[ "$CODE" = "200" ] && ok "终止 → 200" || bad "终止返回 $CODE：$(cat "$WORK/block.json")"
curl -sS -H "X-Monitor-Token: $TOKEN" "$BASE/api/monitor/stats" -o "$WORK/stats-blocked.json"
"$PY" - "$WORK/stats-blocked.json" <<'PYB' && ok "终止后：行 state=blocked、原因对象、counts.blocked=1" || bad "终止后监考行/计数不一致（见上）"
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
row = next(r for r in d["students"] if r["id"] == 2021002)
assert row["state"] == "blocked", row
assert row["session"] == 0, row
assert row.get("blocked_reason", {}).get("reason") == "冒烟终止", row
assert d["counts"]["blocked"] == 1, d["counts"]
PYB
sleep 1.1
CODE=$(curl -sS -H "X-Monitor-Token: $TOKEN" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021002}' -X POST "$BASE/api/monitor/unblock" \
  -o "$WORK/unblock.json" -w '%{http_code}')
[ "$CODE" = "200" ] && ok "解除 → 200" || bad "解除返回 $CODE：$(cat "$WORK/unblock.json")"
curl -sS -H "X-Monitor-Token: $TOKEN" "$BASE/api/monitor/stats" -o "$WORK/stats-unblocked.json"
"$PY" - "$WORK/stats-unblocked.json" <<'PYU' && ok "解除后：行恢复 not_logged_in、counts.blocked=0" || bad "解除后行状态/计数未恢复（见上）"
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
row = next(r for r in d["students"] if r["id"] == 2021002)
assert row["state"] == "not_logged_in", row
assert row.get("blocked_reason") is None, row
assert d["counts"]["blocked"] == 0, d["counts"]
PYU
cleanup
trap - EXIT

# 6) tls-only + 明文 → 写操作 403
PORT2=$(free_port)
ANS2="$WORK/ans2"
"$SERVER" --package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$ANS2" \
  --port "$PORT2" --http-redirect-port 0 --time-check off --login-rate-limit 0 \
  --tls off --roster "$WORK/roster.txt" --monitor-write-mode tls-only >"$WORK/server2.log" 2>&1 &
PID2=$!
for _ in $(seq 1 60); do
  curl -sS -o /dev/null "http://127.0.0.1:$PORT2/monitor" && break
  sleep 0.5
done
TOKEN2=$(tr -d '\r\n' <"$ANS2/monitor.token")
CODE=$(curl -sS -H "X-Monitor-Token: $TOKEN2" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' -X POST "http://127.0.0.1:$PORT2/api/monitor/collect" -o /dev/null -w '%{http_code}')
[ "$CODE" = "403" ] && ok "tls-only 下明文写 → 403" || bad "tls-only 下明文写返回 $CODE（应为 403）"
kill "$PID2" 2>/dev/null
wait "$PID2" 2>/dev/null

# 7) 弱令牌必须拒绝启动（否则「替全班收卷」的凭据可被枚举）
run_expect_fail "弱令牌 --monitor-token abc" "$WORK/weak.log" "monitor-token" \
  --package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$WORK/ans3" \
  --port "$(free_port)" --http-redirect-port 0 --time-check off \
  --tls off --monitor-token abc

# 8) P1-4 补漏：**没有 --roster** 时，被终止学生原来会整行从表格消失
#    （students=[] 但 counts.blocked=1）。现在必须仍有一行 state=blocked。
PORT3=$(free_port)
ANS3="$WORK/ans3-noroster"
"$SERVER" --package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$ANS3" \
  --port "$PORT3" --http-redirect-port 0 --time-check off --login-rate-limit 0 \
  --tls off >"$WORK/server3.log" 2>&1 &
PID3=$!
for _ in $(seq 1 60); do
  curl -sS -o /dev/null "http://127.0.0.1:$PORT3/monitor" && break
  sleep 0.5
done
TOKEN3=$(tr -d '\r\n' <"$ANS3/monitor.token")
BASE3="http://127.0.0.1:$PORT3"
curl -sS -c "$WORK/c3.txt" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' "$BASE3/api/login" -o /dev/null
curl -sS -H "X-Monitor-Token: $TOKEN3" -H 'Content-Type: application/json' -H 'X-EES-CSRF: 1' \
  -d '{"student_id":2021001}' -X POST "$BASE3/api/monitor/block" -o /dev/null
curl -sS -H "X-Monitor-Token: $TOKEN3" "$BASE3/api/monitor/stats" -o "$WORK/stats-noroster.json"
"$PY" - "$WORK/stats-noroster.json" <<'PYN' && ok "无名单：被终止学生仍列一行 state=blocked（不再整行消失）" || bad "无名单时被终止学生从表格消失（见上）"
import json, sys
d = json.load(open(sys.argv[1], encoding="utf-8"))
assert d.get("roster_known") is False, d
assert len(d["students"]) == 1, d
row = d["students"][0]
assert row["id"] == 2021001 and row["state"] == "blocked", row
assert d["counts"]["blocked"] == 1, d["counts"]
PYN
kill "$PID3" 2>/dev/null
wait "$PID3" 2>/dev/null

echo
if [ "$FAIL" -eq 0 ]; then
  echo "✓ 监考页冒烟通过"
  exit 0
else
  echo "✗ 监考页冒烟失败：$FAIL 项"
  exit 1
fi
