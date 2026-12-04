#!/usr/bin/env bash
# 外部证书自检冒烟：用 `--gen-cert` 现造两套自签证书，验证四种启动结果。
#
# 为什么需要这个脚本：自检逻辑的 6 条单元测试都在 Rust 里直接调 `check_external()`，
# 覆盖不到「CLI 参数解析 → 分级 → 退出码 → 横幅文案」这一层集成面。
# v1.6.0 发版时就是靠手工跑真二进制验证的，这里把它固化成可重复的门禁。
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
# 二进制定位：CI 的 release-preflight 用 `cargo build --release --target <triple>` 构建，
# 产物在 `target/<triple>/release`；本地是 `target/release`。两处都认。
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

WORK="$ROOT/target/tls-cert-smoke"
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

# ---------------------------------------------------------------- 准备考试包
MASTER=$("$BUILDER" keygen 2>/dev/null | tr -d '\r\n')
[ "${#MASTER}" -eq 64 ] || { echo "keygen 输出异常"; exit 1; }
START=$("$PY" -c "import datetime;print((datetime.datetime.now(datetime.UTC)-datetime.timedelta(minutes=30)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
END=$("$PY" -c "import datetime;print((datetime.datetime.now(datetime.UTC)+datetime.timedelta(hours=2)).strftime('%Y-%m-%dT%H:%M:%SZ'))")
cat >"$WORK/live.json" <<JSON
{"version":2,"salt":"00112233445566778899aabbccddeeff","sessions":[
 {"session_id":1,"start":"$START","end":"$END","students":[2021001],
  "exams":[{"file":"demo/math.json","pick":1}]}]}
JSON
EXAM_MASTER=$MASTER "$BUILDER" build --manifest "$WORK/live.json" --banks "$ROOT/banks" \
  --stub "$CLIENT" --out "$WORK/pkg" --emit-keyfile "$WORK/key.txt" >"$WORK/build.log" 2>&1 ||
  { echo "打包失败："; tail -3 "$WORK/build.log"; exit 1; }

# ---------------------------------------------------------------- 四套证书
# A/B 两套「默认 hosts」，C 只有 10.0.0.9，D 只有 ::1
for d in A B; do
  "$SERVER" --gen-cert --answers-dir "$WORK/$d" --tls-host 127.0.0.1 >/dev/null 2>&1 ||
    { echo "生成证书 $d 失败"; exit 1; }
done
# C 需要一张「SAN 只有 10.0.0.9」的窄证书：v1.10.3 起 --tls-host 是追加语义，
# `--gen-cert` 一定覆盖默认候选地址，造不出「SAN 缺地址」，只能用 openssl 手做。
mkdir -p "$WORK/C/tls"
if command -v openssl >/dev/null 2>&1; then
  # 有的 Windows 环境（conda 自带 openssl）OPENSSL_CONF 指向不存在的文件；显式给一份
  # 最小配置，既绕开环境问题，也保证 SAN 恰好只有 10.0.0.9。
  cat >"$WORK/C/narrow.cnf" <<CNF
[req]
distinguished_name = dn
prompt = no
x509_extensions = v3
[dn]
CN = ees-smoke-narrow
[v3]
subjectAltName = IP:10.0.0.9
basicConstraints = critical,CA:FALSE
keyUsage = critical,keyCertSign,digitalSignature
extendedKeyUsage = serverAuth
CNF
  OPENSSL_CONF="$WORK/C/narrow.cnf" openssl req -x509 -newkey rsa:2048 -nodes -days 2 \
    -keyout "$WORK/C/tls/server.key" -out "$WORK/C/tls/server.crt" >/dev/null 2>&1 ||
    { echo "生成窄证书失败"; exit 1; }
else
  echo "  ! 缺 openssl：跳过「SAN 缺地址」两组用例"
  SKIP_NARROW=1
fi
"$SERVER" --gen-cert --answers-dir "$WORK/D" --tls-host ::1 >/dev/null 2>&1 || exit 1

run_expect_fail() {
  local desc=$1 log=$2 want=$3
  shift 3
  # 后台跑 + 20 秒上限：如果「本应拒绝启动」的用例真的启动了，前台会永远等下去，
  # 整个门禁变成挂死（v1.10.3 就踩过：SAN 追加语义让 strict 用例不再失败）。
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
    bad "$desc：应当拒绝启动，却一直在运行（已强制结束）"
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

run_expect_start() {
  local desc=$1 log=$2
  shift 2
  local port
  port=$(free_port)
  "$SERVER" --package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$WORK/ans-$port" \
    --port "$port" --http-redirect-port 0 --time-check off "$@" >"$log" 2>&1 &
  local pid=$!
  local i
  for i in $(seq 1 40); do
    if grep -q '考试服务已启动' "$log"; then break; fi
    if ! kill -0 "$pid" 2>/dev/null; then break; fi
    sleep 0.5
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
  fi
  if grep -q '考试服务已启动' "$log"; then
    ok "$desc：正常启动"
  else
    bad "$desc：未能启动，日志：$(tail -3 "$log" | tr '\n' ' ')"
  fi
}

BASE=(--package "$WORK/pkg" --keyfile "$WORK/key.txt" --answers-dir "$WORK/ans" --port 0 --tls-host 127.0.0.1 --time-check off)

echo "外部证书自检冒烟："

# 1) 私钥与证书不配套 → 必须拒绝启动，且提示「不匹配」
run_expect_fail "私钥与证书不配套" "$WORK/1.log" "不匹配" \
  "${BASE[@]}" --tls-cert "$WORK/A/tls/server.crt" --tls-key "$WORK/B/tls/server.key"

# 2) 配套 → 必须启动，且横幅写明自检通过
# 证书 A 由 --gen-cert 生成（v1.10.3 起默认 SAN 覆盖本机候选 + 127.0.0.1）；
# 这里仍显式给 --tls-host 127.0.0.1，验证「追加」不会把默认 hosts 挤掉。
run_expect_start "配套证书" "$WORK/2.log" \
  --tls-host 127.0.0.1 \
  --tls-cert "$WORK/A/tls/server.crt" --tls-key "$WORK/A/tls/server.key"
grep -q '外部证书自检通过' "$WORK/2.log" && ok "横幅含「外部证书自检通过」" ||
  bad "横幅缺少「外部证书自检通过」：$(grep -m1 '外部证书' "$WORK/2.log" || echo 无)"

# 3) SAN 不覆盖 + strict → 拒绝启动；同一套证书在默认 warn 下应当启动（只告警）
if [ "${SKIP_NARROW:-0}" != "1" ]; then
  run_expect_fail "SAN 缺地址 + strict" "$WORK/3.log" "strict" \
    "${BASE[@]}" --tls-cert "$WORK/C/tls/server.crt" --tls-key "$WORK/C/tls/server.key" --tls-check strict
  run_expect_start "SAN 缺地址 + warn" "$WORK/3b.log" \
    --tls-cert "$WORK/C/tls/server.crt" --tls-key "$WORK/C/tls/server.key"
fi

# 4) 带方括号的 IPv6 地址要被接受（横幅会打印 https://[::1]:端口，老师很容易照抄）
run_expect_start "IPv6 方括号地址" "$WORK/4.log" \
  --tls-host '[::1]' --tls-cert "$WORK/D/tls/server.crt" --tls-key "$WORK/D/tls/server.key"

# 5) --tls-check-host 收窄自检范围：多网卡教师机上 strict 会被与考试无关的虚拟网卡
#    地址卡死（v1.13.3 检视 P3-05）。窄证书 C 只覆盖 10.0.0.9：
#    - 默认 strict 拒绝（用例 3 已覆盖）；
#    - 显式 --tls-check-host 10.0.0.9 后 strict 必须能启动（只自检这一个地址）。
if [ "${SKIP_NARROW:-0}" != "1" ]; then
  run_expect_start "--tls-check-host 收窄后 strict 可启动" "$WORK/5.log" \
    --tls-cert "$WORK/C/tls/server.crt" --tls-key "$WORK/C/tls/server.key" \
    --tls-check strict --tls-check-host 10.0.0.9
  grep -q '外部证书自检通过' "$WORK/5.log" && ok "收窄后横幅含「外部证书自检通过」" ||
    bad "收窄后横幅缺少自检结论：$(grep -m1 '外部证书' "$WORK/5.log" || echo 无)"
else
  echo "  ! 缺 openssl：跳过 --tls-check-host 用例"
fi

echo
if [ "$FAIL" -eq 0 ]; then
  echo "✓ 外部证书自检冒烟通过"
  exit 0
else
  echo "✗ 外部证书自检冒烟失败：$FAIL 项"
  exit 1
fi
