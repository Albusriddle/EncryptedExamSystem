#!/usr/bin/env node
// 学生端 / 监考页前端自测：纯函数断言 + 静态契约断言。
//
// 为什么需要它：仓库里此前**没有任何** app.js / monitor.js 的自动化测试，而
// `roster_known` 字段路径写错、`tls-only` 误禁用写按钮这类缺陷都是 10 行断言就能抓到的
// （两处都真实发生过）。这里用 Node 内置模块跑，零依赖、可直接进 CI。
//
//   node scripts/test-frontend.mjs
//
// 退出码：0 = 全绿；1 = 有失败项。

import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(import.meta.url);

const monitorJsPath = join(ROOT, 'crates/server/assets/monitor.js');
const monitor = require(monitorJsPath);

const read = (rel) => readFileSync(join(ROOT, rel), 'utf8');
const APP_JS = read('crates/server/assets/app.js');
const APP_CSS = read('crates/server/assets/app.css');
const MON_JS = read('crates/server/assets/monitor.js');
const MON_CSS = read('crates/server/assets/monitor.css');
const INDEX_HTML = read('crates/server/src/index.html');
const MON_HTML = read('crates/server/src/monitor.html');

let passed = 0;
const failures = [];

function check(name, fn) {
  try {
    fn();
    passed += 1;
    console.log('PASS  ' + name);
  } catch (err) {
    failures.push([name, err && err.message]);
    console.log('FAIL  ' + name + ' — ' + (err && err.message));
  }
}

function eq(actual, expected, label) {
  if (actual !== expected) {
    throw new Error((label ? label + '：' : '') + '期望 ' + JSON.stringify(expected) + '，实际 ' + JSON.stringify(actual));
  }
}

function ok(cond, label) {
  if (!cond) throw new Error(label || '断言失败');
}

function has(text, needle, label) {
  if (!text.includes(needle)) throw new Error((label || '') + ' 未包含 ' + JSON.stringify(needle));
}

function hasNot(text, needle, label) {
  if (text.includes(needle)) throw new Error((label || '') + ' 不应包含 ' + JSON.stringify(needle));
}

// 注释里会写「原来读的是 counts.roster_known」这类历史说明——静态断言只看**代码**，
// 否则修好之后反而被自己的注释判红。
function stripJsComments(text) {
  return text.replace(/\/\*[\s\S]*?\*\//g, '').replace(/(^|[^:])\/\/.*$/gm, '$1');
}
const MON_CODE = stripJsComments(MON_JS);

// ---------------------------------------------------------------- 监考页纯函数

check('stateText 覆盖六种状态', () => {
  eq(monitor.stateText('answering'), '作答中');
  eq(monitor.stateText('not_logged_in'), '未登录');
  eq(monitor.stateText('blocked'), '已终止');
  eq(monitor.stateText('unknown-state'), 'unknown-state');
});

check('fmtAgo 分/秒格式正确', () => {
  eq(monitor.fmtAgo(0), '0 秒前');
  eq(monitor.fmtAgo(70), '1 分 10 秒前');
  eq(monitor.fmtAgo(120), '2 分前');
  eq(monitor.fmtAgo(null), '—');
});

check('badgeTitle：终止原因优先且与交卷时间分两行', () => {
  const text = monitor.badgeTitle({ blocked_reason: '违纪', submitted_at: 1700000000 });
  const lines = text.split('\n');
  eq(lines.length, 2);
  ok(lines[0].startsWith('终止原因：违纪'), '终止原因应排第一行：' + text);
  ok(lines[1].startsWith('已交卷：'), '交卷时间应在第二行：' + text);
  eq(monitor.badgeTitle({}), '');
});

check('pendingCount / batchBtnText 与服务端口径一致', () => {
  const counts = { logged_in: 5, exported: 2 };
  eq(monitor.pendingCount(counts), 3);
  eq(monitor.batchBtnText(counts), '批量收卷（未交卷 3 人）');
  eq(monitor.pendingCount(null), 0);
});

check('remainText 倒计时与到点文案', () => {
  eq(monitor.remainText(0, 0), '');
  eq(monitor.remainText(1000, 935000), '剩余 1:05');
  eq(monitor.remainText(100, 100 * 1000), '已到结束时间');
});

// 这三条是本轮修的 P1：服务端把 roster_known 放在 stats **顶层**，页面原来读 counts 里的同名字段。
check('countItems：roster_known=false 时显示「名单未提供」', () => {
  const counts = { roster: 30, logged_in: 3, online: 3, submitted: 1, sealing: 0, not_logged_in: 27, blocked: 0 };
  eq(monitor.countItems(counts)[0][0], '名单', '缺省应视为名单已知');
  eq(monitor.countItems(counts, true)[0][0], '名单');
  const unknown = monitor.countItems(counts, false);
  eq(unknown[0][0], '名单未提供');
  eq(unknown[5][0], '只列已登录');
  // 兼容旧调用：没传第二参数时读 counts 里的同名字段
  eq(monitor.countItems({ ...counts, roster_known: false })[0][0], '名单未提供');
});

check('writesAllowed：只认服务端 writes_allowed 字段', () => {
  eq(monitor.writesAllowed({ writes_allowed: false }), false);
  eq(monitor.writesAllowed({ writes_allowed: true }), true);
  eq(monitor.writesAllowed({}), true, '旧服务端没有该字段时应允许');
  eq(monitor.writesAllowed(null), true);
});

check('opsAvailability：tls-only/明文禁写时三个按钮全部不可用', () => {
  const answering = { state: 'answering' };
  eq(monitor.opsAvailability(answering, true, false).collect, true);
  eq(monitor.opsAvailability(answering, true, false).block, true);
  const blocked = monitor.opsAvailability(answering, false, false);
  eq(blocked.collect, false);
  eq(blocked.block, false);
  eq(blocked.writeBlocked, true);
  // 忙时（一次写操作还没回来）也不允许再点
  eq(monitor.opsAvailability(answering, true, true).collect, false);
  // 已交卷：不能再收卷，但可以终止
  eq(monitor.opsAvailability({ state: 'submitted' }, true, false).collect, false);
  eq(monitor.opsAvailability({ state: 'submitted' }, true, false).block, true);
  // 被终止：只能解除；禁写时解除也不可用
  eq(monitor.opsAvailability({ state: 'blocked' }, true, false).unblock, true);
  eq(monitor.opsAvailability({ state: 'blocked' }, false, false).unblock, false);
  // 未登录：没有卡可封，两个都不给
  const notLogged = monitor.opsAvailability({ state: 'not_logged_in' }, true, false);
  eq(notLogged.collect, false);
  eq(notLogged.block, false);
});

check('collectAllState：禁写优先，其次是没人可收', () => {
  const counts = { logged_in: 2, exported: 0 };
  const blocked = monitor.collectAllState(counts, false, false);
  eq(blocked.disabled, true);
  ok(blocked.title.includes('服务端已禁用写操作'), '禁用原因应写清：' + blocked.title);
  const ready = monitor.collectAllState(counts, true, false);
  eq(ready.disabled, false);
  ok(ready.title.includes('封存'), '可用提示：' + ready.title);
  const empty = monitor.collectAllState({ logged_in: 0, exported: 0 }, true, false);
  eq(empty.disabled, true);
  eq(empty.title, '没有未交卷的学生');
  eq(monitor.collectAllState(counts, true, true).disabled, true);
});

check('netErrText：网络错误翻译成中文，业务错误保留原文', () => {
  eq(monitor.netErrText(new Error('Failed to fetch')), '无法连接服务器');
  eq(monitor.netErrText(Object.assign(new Error('x'), { name: 'TimeoutError' })), '请求超时');
  eq(monitor.netErrText(new Error('学号或 PIN 不正确')), '学号或 PIN 不正确');
  eq(monitor.netErrText(new Error('')), '未知错误');
});

// ---------------------------------------------------------------- 监考页静态契约

check('monitor.js 不再读 counts.roster_known', () => {
  hasNot(MON_CODE, 'counts.roster_known', '旧字段路径');
  has(MON_CODE, 'stats.roster_known', '应读 stats 顶层字段');
});

check('monitor.js 写权限判定不再依赖 write_mode', () => {
  hasNot(MON_CODE, 'write_mode', '旧的猜法');
  has(MON_CODE, 'writes_allowed', '应按 writes_allowed 判定');
});

check('monitor.css 确认框保留换行 + 手机断点', () => {
  has(MON_CSS, 'white-space: pre-line', '确认框正文');
  has(MON_CSS, '@media (max-width: 720px)', '手机断点');
  has(MON_CSS, 'position: sticky', '操作列吸附');
});

check('monitor.html 计数区有 aria-live、明文告警给出 tls-only', () => {
  has(MON_HTML, 'aria-live="polite"', '计数区');
  has(MON_HTML, 'tls-only', '明文告警应给出禁写开关');
});

// ---------------------------------------------------------------- 学生页静态契约

check('index.html：noscript + 表单 + 地址提示 + 重试按钮', () => {
  has(INDEX_HTML, '<noscript>');
  has(INDEX_HTML, 'id="loginForm"');
  has(INDEX_HTML, 'id="loginAddr"');
  has(INDEX_HTML, 'id="submitRetryBtn"');
  has(INDEX_HTML, 'aria-label="学号"');
});

check('app.js：超时、持久交卷失败、中文网络错误、轮询断开提示', () => {
  has(APP_JS, 'AbortSignal.timeout', '请求超时');
  has(APP_JS, '正在交卷', '提交中状态');
  has(APP_JS, '重试交卷', '交卷失败重试');
  has(APP_JS, 'netErrText', '错误映射');
  has(APP_JS, '与服务器断开', '空闲轮询断开提示');
  has(APP_JS, 'loginForm', '表单提交接线');
});

check('app.css：横幅让位、toast 不被盖、顶栏不透明', () => {
  has(APP_CSS, 'body.has-net', '横幅出现时给 body 让位');
  has(APP_CSS, 'z-index:6', 'toast 应高于横幅');
  has(APP_CSS, 'background:#f6f7f9', 'sticky 顶栏显式底色');
  has(APP_CSS, '@media (max-width: 640px)', '小屏顶栏换行');
});

// ---------------------------------------------------------------- HTML/安全体检

check('HTML 标签配平（常用非空元素）', () => {
  const tags = [
    'html', 'head', 'body', 'div', 'section', 'form', 'p', 'button', 'span', 'strong',
    'table', 'thead', 'tbody', 'tr', 'th', 'td', 'dialog', 'menu', 'noscript', 'script',
    'main', 'header', 'h1', 'h2', 'code', 'label', 'textarea',
  ];
  for (const [name, html] of [['index.html', INDEX_HTML], ['monitor.html', MON_HTML]]) {
    for (const tag of tags) {
      const open = (html.match(new RegExp('<' + tag + '[\\s>]', 'g')) || []).length;
      const close = (html.match(new RegExp('</' + tag + '>', 'g')) || []).length;
      eq(open, close, name + ' 的 <' + tag + '> 数量');
    }
  }
});

check('CSP 合规：无内联事件/内联样式/eval', () => {
  for (const [name, text] of [['index.html', INDEX_HTML], ['monitor.html', MON_HTML]]) {
    hasNot(text, 'onclick=', name);
    hasNot(text, 'onchange=', name);
    hasNot(text, 'style="', name);
  }
  for (const [name, text] of [['app.js', APP_JS], ['monitor.js', MON_JS]]) {
    hasNot(text, 'eval(', name);
    hasNot(text, 'new Function(', name);
  }
});

// ---------------------------------------------------------------- 汇总

const total = passed + failures.length;
console.log('');
console.log('前端自测：' + passed + '/' + total + ' 通过' + (failures.length ? '，' + failures.length + ' 失败' : ''));
if (failures.length) {
  for (const [name, msg] of failures) console.log('  ✗ ' + name + ' — ' + msg);
  process.exitCode = 1;
}
