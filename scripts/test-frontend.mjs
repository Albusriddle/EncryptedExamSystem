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

import { execFileSync } from 'node:child_process';
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const require = createRequire(import.meta.url);

/// 语法门禁/变异自测的临时目录：写 `target/`（被 .gitignore 覆盖，AGENTS §3 要求）。
const GATE_DIR = join(ROOT, 'target', 'frontend-gate');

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

// ---------------------------------------------------------------- 门禁基础设施（v1.13.4）
//
// 背景：v1.13.3 时把 `let brokenSyntax = ;` 追加进 app.js，本脚本 46/46 仍然全绿，
// 而浏览器里整页白屏（v1.13.3 检视 W-P2-5）。这里把「语法错误」与「冲突标记」
// 两类零成本门禁固化进来。

/// 对仓库内真实 JS 文件跑 `node --check`（失败会抛非零退出，由 check() 记红）。
function nodeSyntaxCheck(relPath) {
  execFileSync(process.execPath, ['--check', join(ROOT, relPath)], { stdio: 'pipe' });
}

/// 扫描未解决的 git 合并冲突标记。
///
/// 只认行首的 `<<<<<<<` / `>>>>>>>`（标记后可跟空格或直接行尾）：`=======` 与 Markdown
/// 的 setext 标题下划线同形，单独匹配会把正常文档判红。
/// 正则与 `scripts/check-release-hygiene.sh` / `scripts/make-release-zip.sh` 统一为
/// `^(<<<<<<<|>>>>>>>)( |$)`：Git 正常写的是 `<<<<<<< HEAD`，但手工编辑可能留下
/// 行尾恰好是标记本身的情况，两边口径必须一致（v1.13.6 检视 P2；infra 已统一另外两处）。
/// 扫描范围排除构建产物/依赖/虚拟环境；`docs/**` 与源码全在范围内（v1.13.3 的
/// `docs/学生端交互规格.md` 带着冲突标记进了发布 ZIP，就是没有这条门禁）。
const CONFLICT_MARKER_RE = /^(<<<<<<<|>>>>>>>)( |$)/;
const DEFAULT_SCAN_EXCLUDES = new Set([
  '.git', 'target', 'node_modules', '.venv', '__pycache__', 'dist', 'build',
  '.ruff_cache', '.pytest_cache', '.tmp-review', 'release', 'out', '.accept', '.dl',
]);
const SCAN_EXTENSIONS = new Set([
  '.md', '.rs', '.js', '.mjs', '.cjs', '.py', '.sh', '.ps1', '.html', '.css',
  '.json', '.toml', '.yml', '.yaml', '.txt', '.gitignore', '.gitattributes',
]);

/// 返回 `文件:行: 内容` 列表；空数组 = 干净。
function scanConflictMarkers(root, excludes = DEFAULT_SCAN_EXCLUDES) {
  const hits = [];
  const walk = (dir) => {
    let entries;
    try {
      entries = readdirSync(dir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const entry of entries) {
      const full = join(dir, entry.name);
      if (entry.isDirectory()) {
        if (excludes.has(entry.name)) continue;
        walk(full);
        continue;
      }
      if (!entry.isFile()) continue;
      const dot = entry.name.lastIndexOf('.');
      const ext = dot >= 0 ? entry.name.slice(dot) : entry.name;
      if (!SCAN_EXTENSIONS.has(ext)) continue;
      let text;
      try {
        if (statSync(full).size > 2 * 1024 * 1024) continue;
        text = readFileSync(full, 'utf8');
      } catch {
        continue;
      }
      text.split('\n').forEach((line, index) => {
        if (CONFLICT_MARKER_RE.test(line)) {
          hits.push(relative(ROOT, full) + ':' + (index + 1) + ': ' + line.trim());
        }
      });
    }
  };
  walk(root);
  return hits;
}

check('JS 语法门禁：app.js / monitor.js 必须通过 node --check', () => {
  nodeSyntaxCheck('crates/server/assets/app.js');
  nodeSyntaxCheck('crates/server/assets/monitor.js');
});

check('JS 语法门禁变异自测：注入语法错误后 node --check 必须失败', () => {
  mkdirSync(GATE_DIR, { recursive: true });
  const bad = join(GATE_DIR, 'broken-syntax.js');
  writeFileSync(bad, 'let brokenSyntax = ;\n', 'utf8');
  let detected = false;
  try {
    execFileSync(process.execPath, ['--check', bad], { stdio: 'pipe' });
  } catch {
    detected = true;
  }
  ok(detected, 'node --check 没有发现注入的语法错误（门禁已失效）');
});

check('全仓冲突标记扫描：不得有未解决的 <<<<<<< / >>>>>>>', () => {
  const hits = scanConflictMarkers(ROOT);
  eq(hits.length, 0, '发现未解决的合并冲突标记：\n  ' + hits.join('\n  '));
});

check('冲突标记扫描变异自测：注入标记必须被扫到，setext 下划线不误报', () => {
  mkdirSync(GATE_DIR, { recursive: true });
  const dir = join(GATE_DIR, 'marker-scan');
  mkdirSync(dir, { recursive: true });
  writeFileSync(
    join(dir, 'bad.md'),
    '<<<<<<< HEAD\nx\n=======\ny\n>>>>>>> origin/main\n',
    'utf8',
  );
  writeFileSync(join(dir, 'ok-setext.md'), '标题\n=====\n\n---\n', 'utf8');
  const hits = scanConflictMarkers(dir, new Set());
  eq(hits.length, 2, '应扫到 1 组冲突的 2 行，实际：' + JSON.stringify(hits));
});

check('冲突标记扫描：行尾直接是标记（无空格）也必须命中，与 hygiene 脚本口径一致', () => {
  mkdirSync(GATE_DIR, { recursive: true });
  const dir = join(GATE_DIR, 'marker-scan-edge');
  mkdirSync(dir, { recursive: true });
  // Git 正常写 `<<<<<<< HEAD`；但手工编辑/截断可能留下行尾恰好是标记本身。
  // 两边脚本（hygiene / make-release-zip）已按 `( |$)` 统一，这里也要一致。
  writeFileSync(
    join(dir, 'bad-edge.md'),
    '<<<<<<< HEAD\nx\n>>>>>>>\n',
    'utf8',
  );
  writeFileSync(join(dir, 'ok-notmarker.md'), '<<<<<<<< 不是标记\n>>>>>>>> 也不是\n', 'utf8');
  const hits = scanConflictMarkers(dir, new Set());
  eq(hits.length, 2, '带空格的 <<<<<<< HEAD 与行尾的 >>>>>>> 都应命中，实际：' + JSON.stringify(hits));
  ok(
    hits.every((hit) => hit.includes('bad-edge.md')),
    '不得扫到不合法的 <<<<<<<<：' + JSON.stringify(hits),
  );
});


// ---------------------------------------------------------------- 源码剥离（断言只认代码）
//
// 注释里会写「原来读的是 counts.roster_known」这类历史说明，也会把文案抄一遍；
// `#[cfg(test)]` 里的断言更是把文案再写一遍。静态断言只看**代码**，否则把真实渲染删掉后
// 反而被注释或测试代码判绿——v1.13.0 的契约断言就因此对注释/测试文案生效过。
// 这里统一在断言前剥离：JS 的 `//` / `/* */`、Rust 的 `//` / `/* */` / `#[cfg(test)]` 项、
// 以及 shell/配置风格的 `#` 行注释。
function stripJsComments(text) {
  return text.replace(/\/\*[\s\S]*?\*\//g, '').replace(/(^|[^:])\/\/.*$/gm, '$1');
}

/// Rust 简单剥法（够用即可，不引入解析器）：
/// 1. 块注释整段删；
/// 2. 行注释删到行尾；`(^|[^:])` 保护 `https://` 这类字符串；
/// 3. `#[cfg(test)]` 覆盖的**测试模块/测试函数**整段删——本仓库测试模块都在文件尾部、
///    以行首 `}` 结束；
/// 4. 但 `#[cfg(test)]` 也可能标在**生产代码里的可观测点**上（例如
///    `#[cfg(test)] state_guard_hook::notify("answer");`）：这种只删除属性行、保留语句，
///    否则「锁外解析」这类接线断言会被自己的剥离逻辑吃掉（v1.13.6 检视 P2-5）。
function stripRustComments(text) {
  const lines = text.replace(/\/\*[\s\S]*?\*\//g, '').split('\n');
  const out = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (line.trim() === '#[cfg(test)]') {
      let j = i + 1;
      while (j < lines.length && lines[j].trim() === '') j += 1;
      const next = j < lines.length ? lines[j].trim() : '';
      const isModule = /^(pub(\([^)]*\))?\s+)?mod\s+\w+\s*(;|\{)$/.test(next);
      const isFn = /^(pub(\([^)]*\))?\s+)?fn\s+\w+/.test(next);
      if (isModule && next.endsWith(';')) {
        i = j + 1; // `mod tests;` 只有声明：连同属性一起删掉
        continue;
      }
      if (isModule || isFn) {
        i = j; // 从 mod/fn 行开始，按行首 `}` 找结尾（嵌套块都缩进）
        while (i < lines.length) {
          const current = lines[i];
          i += 1;
          if (/^\}\s*$/.test(current)) break;
        }
        continue;
      }
      i += 1; // 语句上的 cfg(test)：只去掉属性，保留代码
      continue;
    }
    out.push(line.replace(/(^|[^:])\/\/.*$/, '$1'));
    i += 1;
  }
  return out.join('\n');
}

/// `#` 行注释（shell / 配置风格）：只认行首或空白后的 `#`，
/// 避免误删 `https://…`、`#fff`、`${…}` 里的内容。
function stripHashComments(text) {
  return text.replace(/(^|\s)#.*$/gm, '$1');
}

const MON_CODE = stripJsComments(MON_JS);
const APP_CODE = stripJsComments(APP_JS);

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

check('monitor.html：计数区不再整块 aria-live，改用 sr-only 变化摘要', () => {
  has(MON_HTML, 'id="countsLive"', '变化摘要节点');
  has(MON_HTML, 'aria-live="polite"', '摘要需要 live 才能被读屏播报');
  hasNot(
    MON_HTML,
    'id="counts" class="counts" aria-label="总体进度" aria-live="polite"',
    '计数区不应整块 aria-live（每 15 s 全量重建会反复播报）',
  );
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

// ---------------------------------------------------------------- 内容防护（v1.11.0）

check('monitor.js switchesText：未登录「—」，已登录 0 次「0」，有次数带单位', () => {
  eq(monitor.switchesText({ state: 'not_logged_in', switches: 0 }), '—');
  eq(monitor.switchesText({ state: 'answering', switches: 0 }), '0');
  eq(monitor.switchesText({ state: 'submitted', switches: 0 }), '0');
  eq(monitor.switchesText({ state: 'answering', switches: 3 }), '3 次');
  eq(monitor.switchesText({ state: 'answering' }), '0', '字段缺失按 0 处理');
});

check('monitor.html 有切屏列且 monitor.js 会渲染它', () => {
  has(MON_HTML, 'col-switch', '表头缺切屏列');
  has(MON_HTML, '>切屏<', '表头文案');
  has(MON_CODE, 'switchesText', '行渲染应使用 switchesText');
});

// app.js 是普通脚本（顶层直接接 DOM），node 下不能 require；用正则把纯函数源码取出来
// 在隔离作用域里执行——测的仍是**仓库里的真实实现**，不是抄一份。
function extractFunction(src, name) {
  const re = new RegExp('function ' + name + '\\([^)]*\\) \\{[\\s\\S]*?\\n\\}');
  const m = src.match(re);
  if (!m) throw new Error('在 app.js 里找不到函数 ' + name);
  // eslint-disable-next-line no-new-func
  return new Function(m[0] + '; return ' + name + ';')();
}

/// 一次取出多个互相引用的纯函数（放进同一个作用域执行）。
function extractFunctions(src, names) {
  const parts = names.map((name) => {
    const re = new RegExp('function ' + name + '\\([^)]*\\) \\{[\\s\\S]*?\\n\\}');
    const m = src.match(re);
    if (!m) throw new Error('在 app.js 里找不到函数 ' + name);
    return m[0];
  });
  // eslint-disable-next-line no-new-func
  return new Function(parts.join('\n') + '; return {' + names.join(',') + '};')();
}

check('水印文本：学号 · 场次 · 实时时间（HH:MM:SS）', () => {
  const watermarkText = extractFunction(APP_JS, 'watermarkText');
  const watermarkDensityClass = extractFunction(APP_JS, 'watermarkDensityClass');
  const at = new Date(2026, 11, 3, 9, 5, 7);
  eq(watermarkText(2021001, 2, at), '学号 2021001 · 场次 #2 · 09:05:07');
  const at2 = new Date(2026, 11, 3, 23, 59, 0);
  eq(watermarkText(1, 1, at2), '学号 1 · 场次 #1 · 23:59:00');
  // 密度按**学号位数**分档（v1.13.3 检视 P3-2）：旧实现按整段文本长度 >26，
  // 7 位学号 + 场次 + 时间必然 29 字符，导致所有真实学号都被判「长学号」。
  eq(watermarkDensityClass(2021001), '', '7 位学号应使用基础密度');
  eq(watermarkDensityClass(1234567890), 'wm-long', '10 位学号应放大空隙');
  eq(watermarkDensityClass(202408010620), 'wm-long', '12 位学号应放大空隙');
  eq(watermarkDensityClass(1), '');
});

check('已保存时间固定 HH:MM:SS（不依赖 locale）', () => {
  const fmtClock = extractFunction(APP_JS, 'fmtClock');
  eq(fmtClock(new Date(2026, 11, 3, 9, 5, 7)), '09:05:07');
  eq(fmtClock(new Date(2026, 0, 2, 0, 0, 0)), '00:00:00');
  eq(fmtClock(new Date(2026, 11, 3, 23, 59, 59)), '23:59:59');
  has(APP_CODE, "'已保存 ' + fmtClock(new Date())", '保存状态应使用 HH:MM:SS');
  hasNot(APP_CODE, 'toLocaleTimeString', '不得再依赖 locale 时间格式');
});

check('倒计时到点显示「已到结束时间」而不是「剩余 已结束」', () => {
  const fmt = extractFunction(APP_JS, 'fmt');
  eq(fmt(0), '0 秒');
  eq(fmt(-5), '0 秒');
  eq(fmt(65), '1分5秒');
  has(APP_CODE, "remaining <= 0 ? '已到结束时间，正在交卷…'", '到点应显示正在交卷');
  hasNot(APP_CODE, '剩余 已结束', '不得再出现「剩余 已结束」');
});

check('index.html 有水印容器与打印提示页', () => {
  has(INDEX_HTML, 'id="wm"', '水印容器');
  has(INDEX_HTML, 'aria-hidden="true"', '水印不应被读屏朗读');
  has(INDEX_HTML, 'id="printNotice"', '打印提示页');
  has(INDEX_HTML, '不支持打印', '打印提示文案');
  has(INDEX_HTML, 'id="switchCount"', '切屏次数提示位');
});

check('app.css：题干不可选、作答框放行、打印隐藏正文', () => {
  has(APP_CSS, 'user-select: none', '题干应禁止选中');
  has(APP_CSS, 'user-select: text', '作答框应恢复选中');
  has(APP_CSS, '@media print', '应有打印样式');
  has(APP_CSS, 'body > *:not(.print-only)', '打印时隐藏正文');
});

check('app.js：水印/防复制/防打印/切屏上报接线', () => {
  has(APP_JS, 'watermarkText', '水印纯函数');
  has(APP_JS, "classList.toggle('wm-long'", '水印按学号位数切换密度类');
  has(APP_CSS, '.wm.wm-long', '长学号水印放大空隙的 CSS');
  has(APP_CSS, '@media (max-width: 820px)', '窄屏水印减少列数/放大空隙');
  has(APP_JS, 'setupWatermark', '水印挂载');
  // 复制拦截只在题目区生效（登录页地址/错误横幅/终态页必须可复制）。
  has(APP_JS, '题目内容不可复制', '复制拦截提示（仅题目区）');
  has(APP_JS, 'inQuestionArea', '复制拦截作用域判定');
  has(APP_JS, 'blockTextCopy', 'copy/cut 拦截');
  has(APP_JS, 'contextmenu', '右键菜单拦截');
  has(APP_JS, "key === 'p'", 'Ctrl+P 拦截');
  has(APP_JS, "/api/monitor/event", '切屏上报端点');
  has(APP_JS, 'reportPageEvent', '切屏上报函数');
  has(APP_JS, 'keepalive', '切页时最后一次上报');
  // 防复制不能误伤作答：必须存在「输入框放行」判定。
  has(APP_JS, 'isAnswerField', '作答框放行判定');
  // 登录页/错误横幅/终态页可复制：拦截函数必须先判作用域再 preventDefault。
  has(APP_JS, 'if (!inQuestionArea(ev.target) && !selectionInQuestionArea()) return;', '非题目区放行');
  hasNot(APP_JS, "toast('考试期间禁止复制题目')", '旧的全页拦截文案');
});

check('防复制判定不拦作答框、只拦题目区（真实源码执行）', () => {
  const isAnswerField = extractFunction(APP_JS, 'isAnswerField');
  const inQuestionArea = extractFunction(APP_JS, 'inQuestionArea');
  const field = { closest: (sel) => (/input|textarea/.test(sel) ? field : null) };
  eq(isAnswerField(field), true, '作答框应放行');
  const stem = { closest: () => null };
  eq(isAnswerField(stem), false, '题干不算作答框');
  const stemInQuestions = { closest: (sel) => (sel === '#questions' ? stemInQuestions : null) };
  eq(inQuestionArea(stemInQuestions), true, '题目区内的元素应被拦');
  const loginAddr = { closest: () => null };
  eq(inQuestionArea(loginAddr), false, '登录页地址/横幅不在题目区，应放行');
  eq(inQuestionArea(null), false);
});

// ---------------------------------------------------------------- 接线有效性（v1.11.1）
//
// 为什么单列一组：v1.11 的自测只断言「app.js 里出现过 blockTextCopy 这个函数名」，
// 把真正注册事件的 `document.addEventListener('copy', blockTextCopy)` 两行删掉，
// 26 条断言仍全绿——测试等于没接上线。这里改成**精确匹配接线语句**：
// 函数定义还在、但注册被删掉时，这些断言必须变红。

check('app.js 接线：copy / cut / contextmenu 三条事件注册必须存在', () => {
  // 精确到「事件名 + 同一个 handler 标识」：只留函数定义不算。
  has(APP_JS, "document.addEventListener('copy', blockTextCopy)", 'copy 接线');
  has(APP_JS, "document.addEventListener('cut', blockTextCopy)", 'cut 接线');
  has(APP_JS, "document.addEventListener('contextmenu'", 'contextmenu 接线');
  has(APP_JS, 'isAnswerField', '右键放行作答框');
});

check('app.js 接线：水印在登录/取卷成功后真正启动', () => {
  // setupWatermark 定义存在还不够，必须在 apply() 里被调用（登录/刷新取卷后挂水印）。
  has(APP_JS, 'setupWatermark(me, mySession)', 'apply() 里必须调用 setupWatermark');
  has(APP_JS, 'setInterval(paint, 1000)', '水印每秒刷新');
});

check('app.js 接线：切屏上报的注册与上报调用必须存在', () => {
  has(APP_JS, "document.addEventListener('visibilitychange'", 'visibilitychange 接线');
  has(APP_JS, "window.addEventListener('blur'", 'blur 接线');
  has(APP_JS, "window.addEventListener('focus'", 'focus 接线');
  has(APP_JS, "reportPageEvent('blur')", 'blur 时必须调用上报函数');
  has(APP_JS, "reportPageEvent(document.visibilityState === 'hidden' ? 'hidden' : 'visible')", '切页上报');
  has(APP_JS, 'keepalive: true', '切页时最后一次上报');
});

// ---------------------------------------------------------------- 学生告知（v1.11.1）

check('登录页学生告知：水印 + 记录离开页面 + 不自动判罚', () => {
  has(INDEX_HTML, '学号水印', '登录页缺「水印」告知');
  has(INDEX_HTML, '记录离开页面次数', '登录页缺「记录」告知');
  has(INDEX_HTML, '不自动判罚', '登录页缺「不自动判罚」告知');
  has(INDEX_HTML, '仅用于考务核对', '登录页缺用途说明');
});

check('监考页切屏语义：只记录窗口失焦、不自动判罚', () => {
  has(MON_HTML, '只记录窗口失焦', '监考页缺「只记录窗口失焦」说明');
  has(MON_HTML, '不自动判罚', '监考页缺「不自动判罚」说明');
  has(MON_HTML, 'switchHint', '说明应常驻表格下方');
  has(MON_CODE, 'switchesText(st)', '行渲染必须用 switchesText');
});

check('学生页顶栏「离开页面 N 次」文案仍存在', () => {
  has(APP_JS, '离开页面 ${n} 次', '顶栏文案');
  has(APP_JS, 'showSwitchCount', '顶栏计数函数');
});

// ---------------------------------------------------------------- 网页回看到点收起（v1.13.1）
//
// review=free 时交卷后会停在只读回看页，页面自己写着「到结束时间后自动收起」，但 v1.13.0
// 之前并没有实现：`updateClock` 的到点分支只处理未交卷的自动交卷，`submitted === true` 后
// 永远走不到，回看页会一直停到学生关页/会话失效。这里同时断言纯函数与真实接线。

check('回看到点收起：reviewExpired 纯函数判定（已交卷 + 有结束时间 + 到点）', () => {
  const reviewExpired = extractFunction(APP_JS, 'reviewExpired');
  eq(reviewExpired(true, 1000, 1000), true, '正好到点应收起');
  eq(reviewExpired(true, 1001, 1000), true, '已过结束时间应收起');
  eq(reviewExpired(true, 999, 1000), false, '未到点不应收起');
  eq(reviewExpired(false, 1001, 1000), false, '未交卷由自动交卷分支处理，不算回看收起');
  eq(reviewExpired(true, 1001, 0), false, '没有结束时间不收起');
  eq(reviewExpired(true, 1001, null), false);
});

check('回看到点收起：updateClock 真实接线到 showDone 的 time 分支', () => {
  has(APP_CODE, 'if (reviewExpired(submitted, serverNow(), endUnix))', '时钟/轮询未调用收起判定');
  has(APP_CODE, "showDone(me, 'time')", '未复用 showDone 的到点分支');
  // 收起判定必须排在「自动交卷」之前：已交卷时自动交卷分支永远进不去，放后面等于没接。
  const reviewAt = APP_CODE.indexOf('reviewExpired(submitted, serverNow(), endUnix)');
  const autoAt = APP_CODE.indexOf('Date.now() >= autoSubmitAt');
  ok(reviewAt > 0 && autoAt > 0 && reviewAt < autoAt, '收起判定必须排在自动交卷分支之前');
});

// ---------------------------------------------------------------- 学生端交互契约（v1.13.0 起）
//
// 背景：`docs/学生端交互规格.md` 把「桌面端与网页端行为/文案/信息架构一致」写成可验收的
// 契约，但只写文档不做断言，下一次改文案/删按钮就会静默漂掉（v1.11 的接线断言已有前例）。
// 这里只读源码与文档，不执行桌面端或浏览器；失败时**逐条打印缺失项**，按提示补文案或改文档。
//
// v1.13.1 起断言**不再匹配注释/测试里的文案**：先剥离注释与 `#[cfg(test)]` 测试段，再要求
// 文案出现在真实渲染/赋值语句里（如 `RichText::new("…")`、`ui.button("…")`、`textContent = '…'`）。
// 末尾两条「变异自测」验证这个前提：改真实文案必须变红、只改注释必须仍然全绿。

const tryRead = (rel) => {
  try {
    return read(rel);
  } catch {
    return null;
  }
};
const GUI_SRC = tryRead('crates/client/src/gui.rs');
const CLIENT_MAIN_SRC = tryRead('crates/client/src/main.rs');
const BUILDER_MAIN_SRC = tryRead('crates/builder/src/main.rs');
const ANSWER_SHEET_SRC = tryRead('crates/common/src/answer_sheet.rs');
const PREFLIGHT_SH = tryRead('scripts/preflight-release.sh');
const TEACHER_MANUAL = tryRead('docs/教师使用手册.md');
const SPEC_SRC = tryRead('docs/学生端交互规格.md');
const BRANDING_SRC = tryRead('branding.json');

// 断言对象一律是剥离注释后的源码。
const GUI_CODE = GUI_SRC === null ? null : stripRustComments(GUI_SRC);
const CLIENT_MAIN_CODE = CLIENT_MAIN_SRC === null ? null : stripRustComments(CLIENT_MAIN_SRC);
const BUILDER_MAIN_CODE = BUILDER_MAIN_SRC === null ? null : stripRustComments(BUILDER_MAIN_SRC);
const ANSWER_SHEET_CODE = ANSWER_SHEET_SRC === null ? null : stripRustComments(ANSWER_SHEET_SRC);
const PREFLIGHT_CODE = PREFLIGHT_SH === null ? null : stripHashComments(PREFLIGHT_SH);
const WEB_PAGE_CODE = APP_CODE + '\n' + INDEX_HTML;

/// 每个共享条目：[关键词, 为什么必须存在, 桌面端真实渲染片段, 网页端真实渲染片段]。
///
/// 注意「切屏次数」不在这里：桌面端界面渲染的是「本场切屏 N 次」，没写「切屏次数」四个字；
/// 它只出现在 `verify-answer-sheet` 的输出（见下面的字段锚点）——按「真实渲染」的要求，
/// 共享列表只保留两端界面上都真实出现的词。
const SHARED_COPY = [
  ['交卷', '交卷动作两端一致', '"确认交卷（不可再修改）"', "submitBtn.textContent = '交卷'"],
  ['已交卷', '交卷后状态两端一致', 'RichText::new("✔ 已交卷")', "title.textContent = '已交卷'"],
  ['回看', '回看语义两端一致', 'ui.button("回看试卷")', "note.textContent = '已交卷，当前为只读回看（到结束时间后自动收起）。'"],
  ['答题卡', '答题卡产物两端一致', '"答题卡已保存到：".to_string()', '${who}答题卡已封存。'],
  ['切屏', '切屏语义两端一致', 'format!("本场切屏 {count} 次（已冻结）")', "el.title = '切屏次数（离开页面次数）：仅用于考务核对，不自动判罚。'"],
];

/// 桌面端专有文案：[关键词, 为什么必须存在, 真实渲染/赋值片段]。
///
/// 注意：交卡三步指引（「接下来这样交卡」「答题卡提交链接」「删除它会导致无法再次提交」）
/// 不再写死在 `gui.rs` 里，单一来源是 `branding.json` 的 `answer_submit_hint`，
/// 由下面「交卡指引来自 branding.json」的断言校验（含文档与变异自测）。
const DESKTOP_COPY = [
  ['答题卡已保存到：', '交卷/结束页大字标题', '"答题卡已保存到：".to_string()'],
  ['复制路径', '答题卡路径操作按钮', '"复制路径"'],
  ['打开所在文件夹', '答题卡路径操作按钮', '"打开所在文件夹"'],
  ['本机已交卷，不能再次作答', '一机一次提交拦截页', 'RichText::new("本机已交卷，不能再次作答")'],
  ['回看试卷', '交卷后回看入口', 'ui.button("回看试卷")'],
  ['本场切屏', '冻结切屏次数', 'format!("本场切屏 {count} 次（已冻结）")'],
  ['（已冻结）', '切屏冻结语义', '次（已冻结）")'],
  ['答题卡未落盘', '未落盘告警', '"答题卡未落盘'],
  ['提交账本', '一机一次提交账本（写入失败必须常驻顶部）', '"⚠ 提交账本'],
];

/// 网页端专有文案：[关键词, 为什么必须存在, 真实渲染/赋值片段]。
const WEB_COPY = [
  ['交卷后不可再修改', '交卷二次确认', "confirm('交卷后不可再修改，确定交卷吗？')"],
  ['答题卡已封存', '交卷/结束结果', '答题卡已封存。'],
  ['只读回看', '回看模式', "note.textContent = '已交卷，当前为只读回看"],
  ['重试交卷', '交卷失败恢复入口', '请点「重试交卷」'],
  ['重新登录', '会话失效恢复入口', '请重新登录。'],
  ['离开页面', '切屏计数展示', '离开页面 ${n} 次'],
  ['正在封存答题卡', '封存中提示', "toast('正在封存答题卡，请稍候…')"],
  ['考试已结束', '到点终态', "title.textContent = '考试已结束'"],
  ['考试已终止', '监考终止终态', "title.textContent = '考试已终止'"],
  // v1.13.4 新增/修正的用户可见行为（P1-3 / W-P2-1 / UX P3-4/P3-5）。
  ['已到结束时间', '倒计时到点文案', '已到结束时间，正在交卷…'],
  ['题目内容不可复制', '复制拦截作用域收窄', '题目内容不可复制'],
  ['每空一格', '填空常驻格式说明', '每空一格，按 ①②③ 顺序填写（自动保存）'],
  ['每处填「行号」', '改错常驻格式说明', '每处填「行号」与「改正后的代码」'],
  ['答题卡正在封存', '503 封存横幅（与网络无关）', '答题卡正在封存：请不要关闭页面，稍候自动重试交卷。'],
];

/// 规格文档必须有的小节（字符串需出现在标题里）。
const SPEC_SECTIONS = ['状态机', '关键文案表', '已批准差异表', '一致性验收'];

/// 规格文档必须写明的差异维度与边界（§5 / §8）。
const SPEC_CLAIMS = [
  ['行为/文案/信息架构一致', '一致性原则'],
  ['不做像素级一致', '一致性原则'],
  ['渲染技术', '差异维度'],
  ['时间来源', '差异维度'],
  ['交卷落盘方式', '差异维度'],
  ['文件归属', '差异维度'],
  ['防护能力', '差异维度'],
  ['网络错误处理', '差异维度'],
  ['开考锁', '暂不实现声明'],
  ['B1', '与 v1.12.0 投放方式重叠的依据'],
  ['暂不实现', '结论'],
  ['网页回看到点收起', '网页回看到点收起的验收口径'],
  ['按进程', '桌面按进程计数的计数口径'],
  ['重启归零', '桌面进程重启后计数归零'],
  ['以卡内', '两端都以答题卡内冻结值为准'],
];

/// 返回「缺失项」描述列表；空数组 = 该组契约全部满足。
/// 真断言与下面的变异自测共用同一个判定函数，避免「测测试」另写一份实现。
function missingCopy(code, entries, platform) {
  return entries
    .filter(([, , pattern]) => !code.includes(pattern))
    .map(
      ([needle, why, pattern]) =>
        platform + '缺「' + needle + '」（' + why + '）：未找到真实渲染/赋值 ' + JSON.stringify(pattern)
    );
}

function missingSharedDesktop(code) {
  return SHARED_COPY.filter(([, , desktopPattern]) => !code.includes(desktopPattern)).map(
    ([needle, why, desktopPattern]) =>
      '桌面 gui.rs 缺「' + needle + '」（' + why + '）：未找到真实渲染 ' + JSON.stringify(desktopPattern)
  );
}

function missingSharedWeb(code) {
  return SHARED_COPY.filter(([, , , webPattern]) => !code.includes(webPattern)).map(
    ([needle, why, , webPattern]) =>
      '网页 app.js 缺「' + needle + '」（' + why + '）：未找到真实渲染/赋值 ' + JSON.stringify(webPattern)
  );
}

// 交卡三步指引的**单一来源**是 branding.json。它是 JSON 而不是源码，所以断言要
// 解析后校验关键片段；`gui.rs` 必须真实引用 `common::branding().answer_submit_hint`，
// 否则「文案在 branding.json 里」只是摆设，界面仍可能显示旧文案。
const ANSWER_HINT_FRAGMENTS = ['①', '②', '③', '不要用 QQ 直接发文件', '删除它会导致无法再次提交'];
// 文档不需要逐字抄 branding.json，但必须写到同样的三步与两条关键后果。
const ANSWER_HINT_DOC_FRAGMENTS = ['①', '②', '③', '不要用 QQ 直接发文件', '删除它会导致无法再次提交'];

/// 校验一段 branding.json 文本；返回缺失项描述（空数组 = 合格）。
/// 真断言与变异自测共用它，避免「测测试」另写一份实现。
function answerHintProblems(brandingText) {
  let parsed;
  try {
    parsed = JSON.parse(brandingText);
  } catch (err) {
    return ['branding.json 不是合法 JSON：' + (err && err.message)];
  }
  const hint = parsed.answer_submit_hint;
  if (typeof hint !== 'string' || hint.length === 0) {
    return ['branding.json 缺 answer_submit_hint（或不是非空字符串）'];
  }
  return ANSWER_HINT_FRAGMENTS.filter((needle) => !hint.includes(needle)).map(
    (needle) => 'branding.json answer_submit_hint 缺 ' + JSON.stringify(needle)
  );
}

/// 文档里的交卡片段：三步编号与两条关键后果都要出现（不要求逐字抄 branding.json）。
function answerHintDocProblems(docText, docName) {
  return ANSWER_HINT_DOC_FRAGMENTS.filter((needle) => !docText.includes(needle)).map(
    (needle) => docName + ' 缺交卡关键片段 ' + JSON.stringify(needle)
  );
}

check('学生端交互契约：共享关键词在桌面与网页源码中真实渲染（剥注释/测试段后）', () => {
  const missing = [];
  if (GUI_CODE === null) missing.push('缺少桌面源码 crates/client/src/gui.rs');
  else missing.push(...missingSharedDesktop(GUI_CODE));
  missing.push(...missingSharedWeb(WEB_PAGE_CODE));
  if (missing.length) throw new Error('缺失 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

// 截取 Rust 源码里从 `marker` 开始到第一个行首 `}` 的顶层项（够用即可，不引入解析器）。
// 本仓库的顶层函数都以行首 `}` 结束，函数内部的块都有缩进，不会误判。
function rustTopLevelItem(code, marker) {
  const start = code.indexOf(marker);
  if (start < 0) return null;
  const rest = code.slice(start);
  const end = rest.indexOf('\n}\n');
  return end < 0 ? rest : rest.slice(0, end + 3);
}

check('gui.rs：桌面端题干不可选中（收窄到试卷子树，与网页端 user-select:none 对齐）', () => {
  if (GUI_CODE === null) throw new Error('缺少 gui.rs，无法断言');
  has(GUI_CODE, 'fn lock_paper_text_selection', '桌面端应有专门关闸函数');
  has(
    GUI_CODE,
    'ui.style_mut().interaction.selectable_labels = false',
    '桌面端必须只改当前 Ui 的 label 选中（不能写 ctx 全局样式）'
  );
  const paper = rustTopLevelItem(GUI_CODE, 'fn render_paper(');
  ok(paper !== null, '缺少 render_paper，无法断言关闸落点');
  has(paper, 'lock_paper_text_selection(ui);', '卷面入口必须调用关闸函数（只锁试卷子树）');
  const update = rustTopLevelItem(GUI_CODE, 'fn update(&mut self, ctx: &egui::Context');
  ok(update !== null, '缺少 ExamApp::update，无法断言没有全局关闸');
  hasNot(
    update,
    'selectable_labels',
    'ExamApp::update 里不得全局关闭 label 选中：会把 Blocked 页路径/顶部错误条一起锁死'
  );
  hasNot(
    GUI_CODE,
    'ctx.style_mut(|style| style.interaction.selectable_labels',
    '不得再出现全局关闸（ctx.style_mut(...selectable_labels...)）'
  );
});

check('学生端交互契约：桌面端专有文案以真实渲染/赋值出现（gui.rs）', () => {
  if (GUI_CODE === null) throw new Error('缺少桌面源码 crates/client/src/gui.rs');
  const missing = missingCopy(GUI_CODE, DESKTOP_COPY, '桌面端');
  if (missing.length) throw new Error('桌面端缺失 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

check('学生端交互契约：网页端专有文案以真实渲染/赋值出现（app.js）', () => {
  const missing = missingCopy(APP_CODE, WEB_COPY, '网页端');
  if (missing.length) throw new Error('网页端缺失 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

// 交卡三步指引：文案在 branding.json（Python/Rust 共用），桌面端必须真实引用它；
// 规格与教师手册必须写出同一组关键片段，否则学生看到的指引、老师培训材料会各说各话。
check('学生端交互契约：交卡指引来自 branding.json 且 gui.rs 真实引用', () => {
  const missing = [];
  if (BRANDING_SRC === null) {
    missing.push('缺少 branding.json');
  } else {
    missing.push(...answerHintProblems(BRANDING_SRC));
  }
  if (GUI_CODE === null) {
    missing.push('缺少桌面源码 crates/client/src/gui.rs');
  } else if (!GUI_CODE.includes('common::branding().answer_submit_hint')) {
    missing.push('gui.rs 未真实使用 common::branding().answer_submit_hint（文案未接到 branding.json）');
  }
  if (SPEC_SRC === null) {
    missing.push('缺少 docs/学生端交互规格.md');
  } else {
    missing.push(...answerHintDocProblems(SPEC_SRC, 'docs/学生端交互规格.md'));
  }
  if (TEACHER_MANUAL === null) {
    missing.push('缺少 docs/教师使用手册.md');
  } else {
    missing.push(...answerHintDocProblems(TEACHER_MANUAL, 'docs/教师使用手册.md'));
  }
  if (missing.length) throw new Error('缺失 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

check('学生端交互契约：docs/学生端交互规格.md 含状态机/文案表/差异表/验收小节', () => {
  if (SPEC_SRC === null) throw new Error('缺少 docs/学生端交互规格.md');
  const missing = SPEC_SECTIONS.filter((s) => !SPEC_SRC.includes(s));
  if (missing.length) throw new Error('规格文档缺失小节 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

check('学生端交互契约：规格文档写明一致性原则、差异维度与开考锁边界', () => {
  if (SPEC_SRC === null) throw new Error('缺少 docs/学生端交互规格.md');
  const missing = SPEC_CLAIMS.filter(([needle]) => !SPEC_SRC.includes(needle)).map(
    ([needle, why]) => '「' + needle + '」（' + why + '）'
  );
  if (missing.length) throw new Error('规格文档缺失声明 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

check('学生端交互契约：focus_lost / --reset-submission / verify-answer-sheet 有实现与文档落点', () => {
  const missing = [];
  if (ANSWER_SHEET_CODE === null) {
    missing.push('缺少 crates/common/src/answer_sheet.rs');
  } else if (!ANSWER_SHEET_CODE.includes('focus_lost')) {
    missing.push('答题卡模型缺 focus_lost 字段');
  }
  if (GUI_CODE === null) {
    missing.push('缺少 crates/client/src/gui.rs');
  } else if (!GUI_CODE.includes('focus_lost')) {
    missing.push('桌面端 gui.rs 未使用 focus_lost');
  }
  if (BUILDER_MAIN_CODE === null) {
    missing.push('缺少 crates/builder/src/main.rs');
  } else if (!BUILDER_MAIN_CODE.includes('切屏次数：')) {
    missing.push('verify-answer-sheet 缺「切屏次数：」输出');
  }
  if (CLIENT_MAIN_CODE === null) {
    missing.push('缺少 crates/client/src/main.rs');
  } else {
    // 断言参数定义与错误文案，而不是「注释里出现过 --reset-submission」。
    for (const [label, pattern] of [
      ['reset_submission 参数', 'reset_submission: bool'],
      ['answers_dir 参数', 'answers_dir: Option<PathBuf>'],
      ['fingerprint 参数', 'fingerprint: Option<String>'],
      ['--reset-submission 错误文案', '"--reset-submission 需要 --kmanifest-file'],
    ]) {
      if (!CLIENT_MAIN_CODE.includes(pattern)) missing.push('客户端缺重置落点 ' + label);
    }
  }
  if (TEACHER_MANUAL === null) {
    missing.push('缺少 docs/教师使用手册.md');
  } else {
    // 手册 8.7 必须能在学生机执行：学生端模板 / kmanifest / 账户前提 / 零删除排查。
    for (const needle of [
      '--reset-submission',
      'focus_lost',
      'stub-template.exe',
      '--kmanifest-file',
      'Windows 账户',
      '零删除',
    ]) {
      if (!TEACHER_MANUAL.includes(needle)) missing.push('教师手册未记录 ' + needle);
    }
  }
  if (missing.length) throw new Error('缺失 ' + missing.length + ' 项：\n  ' + missing.join('\n  '));
});

// ---------------------------------------------------------------- v1.13.4 行为契约
//
// 这一组把本轮修的用户可见缺陷固定下来：删掉实现/改错形状时本脚本必须变红。
// 静态断言之外，纯函数（badgeTitle/opsAvailability 等）直接执行仓库实现。

const SERVER_MAIN = read('crates/server/src/main.rs');
const MONITOR_RS = read('crates/server/src/monitor.rs');
const ANSWER_PARSE_RS = read('crates/server/src/answer_parse.rs');
const TLS_MATERIAL_RS = read('crates/server/src/tls/material.rs');

// 断言对象一律是**剥注释后**的源码（与上面 GUI_CODE 同一约定）：注释里写「旧实现是…」
// 不能让门禁变绿，也不能因为注释提到某个已删函数而假红；`#[cfg(test)]` 段同样剥掉。
const SERVER_MAIN_CODE = stripRustComments(SERVER_MAIN);
const MONITOR_CODE = stripRustComments(MONITOR_RS);
const ANSWER_PARSE_CODE = stripRustComments(ANSWER_PARSE_RS);
const TLS_MATERIAL_CODE = stripRustComments(TLS_MATERIAL_RS);

/// 取 Rust 顶层函数体（本仓库 rustfmt 下函数结尾的 `}` 在行首、嵌套块都缩进）。
function rustFnBody(code, signature) {
  const start = code.indexOf(signature);
  if (start < 0) return null;
  const end = code.indexOf('\n}', start);
  if (end < 0) return null;
  return code.slice(start, end + 2);
}

/// 服务端关键接线检查（返回缺失项列表）。
///
/// 把「标识符在源码里出现过」升级为「调用真的发生在对应函数体内」：旧断言只 grep
/// `ConnSlot` 字面量，把 `handle()` 里的 `ConnSlot::acquire` 删掉、或把
/// `/api/answer` 的解析移回全局锁内，整套断言仍会全绿（v1.13.6 检视 P2-5）。
function serverWiringProblems(src) {
  const code = stripRustComments(src);
  const misses = [];
  const want = (label, body, needle) => {
    if (body === null) misses.push(label + '：找不到函数体');
    else if (!body.includes(needle)) misses.push(label + '：函数体缺少 ' + JSON.stringify(needle));
  };

  const handle = rustFnBody(code, 'fn handle_with_deadline(');
  want('handle', handle, 'ConnSlot::acquire(&app, peer)');
  want('handle', handle, 'rejected_conns.fetch_add');
  want('handle', handle, '连接数过多');
  want('handle', handle, 'HandshakeIo::new(');
  want('handle', handle, 'complete_handshake(');
  want('handle', handle, 'tls_handshake_timeouts');

  const paperBody = rustFnBody(code, 'fn paper(');
  want('paper', paperBody, 'state_guard_hook::notify("paper")');
  want('paper', paperBody, 'Arc::clone(&st.answers)');
  want('paper', paperBody, 'rate_record(');
  if (paperBody !== null && paperBody.includes('json!(st.answers)')) {
    misses.push('paper：整卡作答不得在锁内 json! 深拷贝');
  }

  const save = rustFnBody(code, 'fn save_answer(');
  want('save_answer', save, 'state_guard_hook::notify("answer")');
  want('save_answer', save, 'answer_parse::normalize(');
  want('save_answer', save, 'rate_peek(');
  want('save_answer', save, 'rate_record(');
  want('save_answer', save, '"Retry-After"');
  if (save !== null) {
    const notifyAt = save.indexOf('state_guard_hook::notify("answer")');
    const parseAt = save.indexOf('answer_parse::normalize(');
    if (!(notifyAt >= 0 && parseAt > notifyAt)) {
      misses.push('save_answer：normalize 必须排在「已放锁」观察点之后');
    }
  }

  const write = rustFnBody(code, 'fn write_response(');
  want('write_response', write, '!resp.suppress_body');
  const route = rustFnBody(code, 'fn route(');
  want('route', route, 'suppress_body()');
  want('route', route, 'method == "HEAD"');

  const webEvent = rustFnBody(code, 'fn web_event(');
  want('web_event', webEvent, 'student.sealed');
  // 监考模块的接线：`block` / `save_blocked` 在 monitor.rs（不在 main.rs）。
  const monitorCode = stripRustComments(MONITOR_RS);
  const block = rustFnBody(monitorCode, 'fn block(');
  want('block', block, 'MAX_BLOCK_REASON_CHARS');
  const saveBlocked = rustFnBody(monitorCode, 'fn save_blocked(');
  want('save_blocked', saveBlocked, 'blocked_write');
  want('save_blocked', saveBlocked, 'unique_tmp_path');
  if (saveBlocked !== null && saveBlocked.includes('with_extension("json.tmp")')) {
    misses.push('save_blocked：不得再用固定 .tmp 名');
  }
  if (!code.includes('student.sealed = restored.sealed')) {
    misses.push('login：重登必须恢复 sealed');
  }

  // TLS 证书有效期：必须用校准时钟（旧实现直接用 OffsetDateTime::now_utc()）。
  const generate = rustFnBody(stripRustComments(TLS_MATERIAL_RS), 'fn generate(');
  want('tls::generate', generate, 'from_unix_timestamp(unix_now()');
  if (generate !== null) {
    const nowLine = generate
      .split('\n')
      .find((line) => line.trim().startsWith('let now ='));
    if (!nowLine || !nowLine.includes('from_unix_timestamp(unix_now()')) {
      misses.push('tls::generate：有效期基准时间没有使用校准时钟（unix_now）');
    }
  }
  return misses;
}

check('监考 P1-4：blocked_reason 对象/字符串两态都不显示 [object Object]', () => {
  const objectShape = monitor.badgeTitle({
    blocked_reason: { at: 1700000000, reason: '违纪' },
    submitted_at: 1699999000,
  });
  ok(objectShape.startsWith('终止原因：违纪'), '对象形状应取 reason：' + objectShape);
  ok(!objectShape.includes('[object Object]'), '不得出现 [object Object]');
  const stringShape = monitor.badgeTitle({ blocked_reason: '换人', submitted_at: 0 });
  ok(stringShape.startsWith('终止原因：换人'), '字符串形状继续兼容：' + stringShape);
  eq(monitor.badgeTitle({}), '');
  eq(monitor.blockedReasonText(null), '');
  eq(monitor.blockedReasonText({ reason: '违纪', at: 1 }), '违纪');
  eq(monitor.blockedReasonAt({ reason: '违纪', at: 42 }), 42);
});

check('监考 P1-4：被终止行（含旧服务端形状）的「解除」必须可达', () => {
  eq(monitor.isBlockedRow({ state: 'blocked', session: 0 }), true);
  // 旧服务端：无会话时输出 not_logged_in + blocked_reason；也要给「解除」按钮。
  eq(monitor.isBlockedRow({ state: 'not_logged_in', blocked_reason: { reason: '违纪', at: 1 } }), true);
  eq(monitor.isBlockedRow({ state: 'not_logged_in', blocked_reason: null }), false);
  eq(monitor.opsAvailability({ state: 'blocked', session: 0 }, true, false).unblock, true);
  eq(
    monitor.opsAvailability(
      { state: 'not_logged_in', blocked_reason: { reason: '违纪', at: 1 } },
      true,
      false,
    ).unblock,
    true,
  );
  eq(monitor.opsAvailability({ state: 'blocked' }, false, false).unblock, false, '禁写时不可解除');
  eq(monitor.opsAvailability({ state: 'not_logged_in' }, true, false).collect, false);
});

check('监考 W-P2-3：persisted=false / audit=failed / removed=false 页面必须告警', () => {
  has(MON_CODE, 'surfaceDurability', '落盘/审计告警函数');
  has(MON_CODE, 'data.persisted === false', '必须检查 persisted');
  has(MON_CODE, "data.audit === 'failed'", '必须检查 audit');
  has(MON_CODE, 'data.removed === false', '解除 removed=false 不能假装成功');
  has(MON_CODE, '重启服务后将失效', 'persisted=false 要说明后果');
  has(MON_CODE, 'events.jsonl 写盘失败', 'audit=failed 要说明后果');
});

check('监考 W-P2-4：确认框 Enter = 确认（取消是 type=button，唯一 submit 是确定）', () => {
  has(MON_HTML, 'id="confirmCancel" class="secondary" type="button"', '取消必须是 button');
  has(MON_HTML, '<button id="confirmOk" class="primary" value="ok">', '确定保持唯一 submit');
  has(MON_CODE, "cancelBtn.addEventListener('click'", '取消按钮由脚本显式关闭');
  has(MON_CODE, 'dlg.returnValue = \'cancel\';', '取消要标记 returnValue');
  // 确认词输入框：不匹配时仍阻止 Enter 提交。
  has(MON_CODE, "if (ev.key === 'Enter' && ok.disabled) ev.preventDefault();", '确认词不匹配时拦 Enter');
});

check('监考 P3-10/P3-14：<dialog> 降级 + 终止原因输入', () => {
  has(MON_CODE, "typeof dlg.showModal !== 'function'", '必须特性检测 showModal');
  has(MON_CODE, 'window.confirm', '降级到原生确认');
  has(MON_CODE, 'window.prompt', '批量收卷降级时仍要求确认词');
  has(MON_CODE, 'buildBlockExtra', '终止原因输入');
  has(MON_CODE, 'blockReason', '原因输入框 id');
  has(MON_CODE, 'DEFAULT_BLOCK_REASON', '原因默认值要集中定义（降级路径也用它）');
  has(MON_CODE, 'const reason = (reasonInput && reasonInput.value.trim()) || DEFAULT_BLOCK_REASON;', '原因要传给 API');
});

check('监考 P3：<dialog> 降级区分确认词与普通输入 + 写后刷新不被闸跳过', () => {
  // 纯函数执行仓库实现：旧实现把「有 buildExtra」当成需要确认词，旧浏览器上点「终止」
  // 会弹「请输入『收卷』二字确认」（v1.13.6 检视 P3）。
  eq(monitor.confirmFallbackKind({ requireWord: true, buildExtra: () => {} }), 'prompt', '批量收卷');
  eq(monitor.confirmFallbackKind({ buildExtra: () => {} }), 'confirm', '终止原因输入不能当确认词');
  eq(monitor.confirmFallbackKind({}), 'confirm', '无附加输入的普通确认');
  has(MON_CODE, 'requireWord: true', '批量收卷必须显式声明需要确认词');
  has(MON_CODE, "confirmFallbackKind(opts) === 'prompt'", '降级路径必须按 requireWord 决定是否 prompt');
  has(MON_CODE, '当前浏览器不支持自定义输入框', '降级时说明原因退回默认值');
  has(MON_CODE, 'refreshQueued', '在途刷新期间的新刷新必须排队（不能静默丢弃）');
  has(MON_CODE, 'setTimeout(() => refresh(false), 0)', '在途请求结束后必须补一次刷新');
  has(MON_CODE, 'inconsistencyShown', '「计数与表格不一致」告警必须能清除');
});

check('监考 P3-6/P3-11：sr-only 摘要去噪 + 明文告警按写权限分文案', () => {
  has(MON_CODE, 'lastCountsSummary', '计数摘要只在变化时更新');
  has(MON_CODE, 'countsLive', '更新 sr-only 节点');
  has(MON_CODE, '已禁用写操作', 'tls-only 生效时明文告警文案应变化');
});

check('学生 W-P2-1：到点自动交卷用「考试已结束」终态，且 409 后不再覆盖', () => {
  has(APP_CODE, "showDone(me, auto ? 'time' : 'submit')", '自动交卷必须传 time');
  has(APP_CODE, 'if (submitted) return;', '保存吃 409 后必须提前返回');
  has(APP_CODE, "toast(auto ? '已到结束时间，答题卡已封存' : '已交卷')", '到点 toast 与主动交卷区分');
});

check('学生 P1-3：填空/改错结构化输入 + 常驻说明 + 提交前格式校验', () => {
  has(APP_CODE, 'structured-row', '结构化输入行');
  has(APP_CODE, "item.qtype === 'fill' && count > 0", '填空结构化分支');
  has(APP_CODE, "item.qtype === 'fix' && count > 0", '改错结构化分支');
  has(APP_CODE, '每空一格，按 ①②③ 顺序填写（自动保存）', '填空常驻说明');
  has(APP_CODE, '每处填「行号」与「改正后的代码」', '改错常驻说明');
  has(APP_CODE, 'answerFormatProblems', '提交前格式自检');
  has(APP_CODE, '以下作答格式可能被判 0 分', '格式问题的明确提示');
  // 旧题库 fallback：格式说明仍在（且不是 placeholder）。
  has(APP_CODE, '每行一条：行号 改正后的代码，例如「3 return x*x;」（自动保存）', '改错 fallback 常驻说明');
  eq(extractFunction(APP_JS, 'encodeFillParts')(['a', 'b']), 'a\nb');
  eq(extractFunction(APP_JS, 'decodeFixRows')('2：return x*x;')[0].line, '2');
});

check('学生 P1-5：改错半填行不提交 + 可见「未完成」提示 + 可访问名称', () => {
  const { fixRowState, encodeFixRows, fixRowsIncomplete } = extractFunctions(APP_JS, [
    'fixRowState',
    'encodeFixRows',
    'fixRowsIncomplete',
  ]);
  eq(fixRowState({ line: '', answer: '' }), 'empty', '两个框都空 = 未作答行');
  eq(fixRowState({ line: '2', answer: '' }), 'incomplete', '只填行号 = 未完成');
  eq(fixRowState({ line: '', answer: 'x' }), 'incomplete', '只填改为 = 未完成');
  eq(fixRowState({ line: '2', answer: 'x' }), 'complete');
  eq(fixRowState({ line: '', answer: 'x' }, true), 'complete', '单行代码允许省略行号');
  // 场景：学生先填行号、停顿超过 600 ms 触发自动保存。旧实现会编码成 "2 " → 服务端 400。
  eq(encodeFixRows([{ line: '2', answer: '' }]), '', '半填行不得进入 payload');
  eq(encodeFixRows([{ line: '2', answer: '' }, { line: '', answer: '' }]), '', '多行时同样过滤');
  eq(encodeFixRows([{ line: '2', answer: 'return x*x;' }]), '2 return x*x;', '完整行照常编码');
  eq(fixRowsIncomplete([{ line: '2', answer: '' }]), true);
  eq(fixRowsIncomplete([{ line: '2', answer: 'x' }]), false);
  // 接线：UI 必须真的用这套判定，并给可见提示。
  has(APP_CODE, 'if (hasIncomplete)', '半填状态必须阻止本题提交');
  has(APP_CODE, 'incompleteByQid[item.id] = true', '半填题必须被记住（交卷前提示）');
  has(APP_CODE, 'row-state', '半填行有可见提示位');
  has(APP_CODE, '未完成：请填', '提示文案要指出缺什么');
  has(APP_CODE, 'incompleteByQid[qid]', '保存时必须跳过半填题');
  has(APP_CODE, "setAttribute('inputmode', 'numeric')", '行号输入应给数字键盘');
  has(APP_CODE, "input.setAttribute('aria-label', ariaLabel)", '结构化输入要有可访问名称');
  has(APP_CODE, '第 ${k + 1} 空', '填空输入的可访问名称要带序号');
  has(APP_CODE, '第 ${k + 1} 处改为', '改错「改为」输入的可访问名称');
});

check('学生 P2-4：429/408/503 视为可重试并尊重 Retry-After', () => {
  has(APP_CODE, 'e.status === 429 || e.status === 408 || e.status === 503', '三种状态都必须走可重试分支');
  has(APP_CODE, 'retrySaveSoon(waitMs)', '429 的退避要使用服务端给的等待时间');
  has(APP_CODE, 'e.retryAfter = Number(retryAfter)', 'api() 要暴露 Retry-After');
  has(APP_CODE, '服务器限速', '429 文案要说明是限速');
  // 这三条状态码不能落进「确定性 4xx」分支（旧实现的 bug）。
  const code = APP_CODE;
  const retryAt = code.indexOf('e.status === 429 || e.status === 408 || e.status === 503');
  const deterministicAt = code.indexOf('e.status >= 400 && e.status < 500');
  ok(retryAt > 0 && deterministicAt > 0 && retryAt < deterministicAt, '可重试分支必须排在确定性 4xx 之前');
});

check('学生 P3：formatProblems 对旧包也做校验（含半填提示、不误报旧填空）', () => {
  const formatProblems = extractFunction(APP_JS, 'formatProblems');
  eq(formatProblems(null, {}, {}).length, 0, '空卷不报问题');
  // 旧题库改错（无 blank_count）：每行必须带行号；缺行号必须报问题（旧实现直接跳过）。
  const legacyFix = {
    sections: [{ items: [{ id: 'q1', qtype: 'fix', body: { code: ['a', 'b', 'c'] } }] }],
  };
  ok(
    formatProblems(legacyFix, { q1: 'return x*x;' }, {}).length > 0,
    '旧包改错缺行号必须报问题（旧实现是死代码）',
  );
  eq(
    formatProblems(legacyFix, { q1: '2 return x*x;' }, {}).length,
    0,
    '旧包合法输入不应误报',
  );
  // 结构化输入：半填行不进 answers，但必须在交卷前提示。
  const structuredFix = {
    sections: [{ items: [{ id: 'q2', qtype: 'fix', body: { code: ['a', 'b'], blank_count: 1 } }] }],
  };
  ok(
    formatProblems(structuredFix, {}, { q2: true }).some((p) => p.includes('未填完')),
    '半填行必须在交卷前提示',
  );
  // 旧题库填空没有预期空数：不应凭「行多」误报。
  const legacyFill = { sections: [{ items: [{ id: 'q3', qtype: 'fill', body: {} }] }] };
  eq(
    formatProblems(legacyFill, { q3: 'a\nb\nc' }, {}).length,
    0,
    '旧包填空没有空数口径，不应误报',
  );
});

check('学生 P3-8：visibilitychange 只注册一次，resubmitAt 死变量已删除', () => {
  has(APP_CODE, 'pollListenersBound', '监听器只绑一次的标记');
  hasNot(APP_CODE, 'resubmitAt', '死变量 resubmitAt 不得残留');
});

check('学生 P3-4：toast 可被读屏播报 + 断线横幅去重', () => {
  has(INDEX_HTML, 'id="toast" class="toast" role="status" aria-live="polite"', 'toast 需要 role/aria-live');
  has(APP_CODE, 'lastNetText', '横幅文案必须去重（避免 alert 重复播报）');
});

check('学生 P3-7：明文告警不再被前端改写', () => {
  hasNot(APP_CODE, 'softenPlaintextHint', '旧的前端改写函数必须删除');
  hasNot(APP_CODE, '本页未加密（HTTP）', '不得用更弱文案覆盖服务端告警');
});

check('学生 P3-5：小字/徽章对比度提升（不再用 #777）', () => {
  has(APP_CSS, 'color:#5f6670', '学生页灰字加深');
  has(MON_CSS, 'color: #5f6670', '监考页灰字加深');
});

check('server P1-2：监考收卷登记 pending_seal 并共用回填，坏卡仍可重导出', () => {
  has(MONITOR_CODE, '.pending_seal', 'claim_for_collect 必须登记 pending_seal');
  has(
    MONITOR_CODE,
    '.insert((snapshot.student_id, snapshot.session_id))',
    'pending_seal 的 key 必须是 (学号, 场次)',
  );
  has(MONITOR_CODE, 'backfill_sealed_student', '收卷第三段必须共用回填（按学号+场次找回重登会话）');
  has(
    MONITOR_CODE,
    '.remove(&(snapshot.student_id, snapshot.session_id));',
    '收卷第三段必须清掉 pending_seal',
  );
  has(MONITOR_CODE, 'reset_stale_export', '坏卡重导出路径必须保留');
  has(MONITOR_CODE, 'valid_sheet_name', 'exported 文件名必须过白名单');
  has(MONITOR_CODE, 'catch_unwind', '封存 panic 必须收敛（P3-07）');
});

check('server P1-4：snapshot ids 并入 blocked，无会话 blocked 行输出 state=blocked', () => {
  has(MONITOR_CODE, 'for id in state.blocked.keys()', 'ids 必须并入封禁表');
  has(MONITOR_CODE, '"state": "blocked"', '无会话 blocked 行必须输出 blocked 状态');
  has(MONITOR_CODE, '"blocked_reason": blocked_reason', '行必须带终止原因对象');
  // counts.blocked 按行统计（不再是 state.blocked.len()）
  hasNot(MONITOR_CODE, 'let blocked = state.blocked.len();', 'blocked 计数必须按行统计');
});

check('server P1-3：fill/fix 走统一解析入口，格式错误明确 400', () => {
  has(SERVER_MAIN_CODE, 'answer_parse::normalize', '保存接口必须调用解析/校验入口');
  hasNot(SERVER_MAIN_CODE, 'fn normalize_answer', '旧的无校验解析必须删除');
  has(ANSWER_PARSE_CODE, '本次未保存', '格式错误文案必须说明「未保存」');
  has(ANSWER_PARSE_CODE, 'normalize_wide', '必须容忍全角冒号/全角数字');
  has(ANSWER_PARSE_CODE, 'normalize_line_no', '行号必须规范化/校验');
});

check('server V-P2-1/V-P2-2：慢连接总时限、连接上限/每 IP、保存限速', () => {
  has(SERVER_MAIN_CODE, 'HEADER_DEADLINE', '请求头绝对截止时间');
  has(SERVER_MAIN_CODE, 'REQUEST_DEADLINE', '单请求总时限');
  has(SERVER_MAIN_CODE, 'MAX_CONNS_PER_IP', '每 IP 连接上限');
  has(SERVER_MAIN_CODE, 'ConnSlot', '连接计数必须 RAII 归还');
  has(SERVER_MAIN_CODE, 'SAVE_RATE_MAX', '按学生保存限速');
  has(SERVER_MAIN_CODE, 'MAX_ANSWER_BYTES', '单题答案上限');
  has(SERVER_MAIN_CODE, 'MAX_TOTAL_ANSWER_BYTES', '整卡答案上限');
});

check('server 接线：ConnSlot/503、TLS 握手绝对截止、锁外解析/序列化、Retry-After', () => {
  const misses = serverWiringProblems(SERVER_MAIN);
  eq(misses.length, 0, '服务端接线缺失：\n  ' + misses.join('\n  '));
  has(SERVER_MAIN_CODE, 'TLS_HANDSHAKE_DEADLINE', 'TLS 握手绝对截止常量');
  has(SERVER_MAIN_CODE, 'PAPER_RATE_MAX', '取卷按学生限速');
});

check('server P3 收口：行数上限 / 原因限长 / 原子写临时名 / HEAD 无 body / sealed', () => {
  has(ANSWER_PARSE_CODE, 'MAX_ANSWER_LINES', '解析前行数上限');
  has(ANSWER_PARSE_CODE, 'check_line_budget', '行数预算在构造前执行');
  has(MONITOR_CODE, 'MAX_BLOCK_REASON_CHARS', '终止原因服务端限长');
  has(MONITOR_CODE, 'char::is_control', '终止原因拒绝控制字符');
  has(SERVER_MAIN_CODE, 'unique_tmp_path', '状态/封禁文件原子写临时名去固定化');
  has(TLS_MATERIAL_CODE, 'TMP_SEQ', 'TLS 私钥临时名去固定化');
  has(ANSWER_PARSE_CODE, 'encode_fixes', '改错编码口径（膨胀检查依赖 encode_fixes）');
  has(SERVER_MAIN_CODE, '编码后', '单题上限按编码后字节判定');
});

// ---------------------------------------------------------------- 变异自测（断言本身可信吗）
//
// 上面的契约断言如果又退回去匹配注释，测试会重新变成自证式。这两条自带反例：
// 改真实文案必须红、只改注释必须绿；二者都走与真断言相同的 missing* 函数。

check('变异自测：改真实渲染文案后契约断言必须变红', () => {
  if (GUI_CODE === null || APP_CODE === null) throw new Error('缺少源码，无法变异');
  const guiMut = GUI_SRC.replaceAll('"复制路径"', '"复制文件路径"');
  ok(guiMut !== GUI_SRC, '变异失败：找不到「复制路径」按钮渲染');
  const guiMutMissing = missingCopy(stripRustComments(guiMut), DESKTOP_COPY, '桌面端');
  ok(guiMutMissing.length > 0, '改了真实按钮文案，桌面契约却仍绿（断言没有真正看代码）');
  eq(missingSharedDesktop(stripRustComments(guiMut)).length, 0, '共享文案不应受按钮变异影响');

  const appMut = APP_JS.replaceAll("title.textContent = '考试已结束'", "title.textContent = '考试结束'");
  ok(appMut !== APP_JS, '变异失败：找不到「考试已结束」终态赋值');
  const appMutMissing = missingCopy(stripJsComments(appMut), WEB_COPY, '网页端');
  ok(appMutMissing.length > 0, '改了真实终态文案，网页契约却仍绿（断言没有真正看代码）');
});

check('变异自测：只改注释不影响断言结果（注释不能算数）', () => {
  if (GUI_CODE === null || APP_CODE === null) throw new Error('缺少源码，无法变异');
  // 往注释里塞满契约文案、甚至塞一行「被注释掉的渲染语句」：剥离后都不该被当真。
  const guiMut =
    GUI_SRC.replace(
      '/// 冻结后的切屏次数提示',
      '/// 改写过的注释：本场切屏 /（已冻结）/ 复制路径 / 答题卡已保存到：'
    ) + '\n// ui.button("复制路径")\n';
  ok(guiMut !== GUI_SRC, '变异失败：找不到可改的注释');
  eq(missingCopy(stripRustComments(guiMut), DESKTOP_COPY, '桌面端').length, 0, '只改桌面注释不应变红');

  const appMut = APP_JS + "\n// title.textContent = '考试已结束'；考试已终止；答题卡已封存。\n";
  eq(missingCopy(stripJsComments(appMut), WEB_COPY, '网页端').length, 0, '只加网页注释不应变红');

  // 剥法自检：只在 `#[cfg(test)]` 里出现的渲染语句必须在断言前被剥掉（否则测试自证）。
  const fakeTestSrc = 'fn x() {}\n#[cfg(test)]\nmod fake {\n    fn t() { let _ = ui.button("复制路径"); }\n}\n';
  hasNot(stripRustComments(fakeTestSrc), 'ui.button("复制路径")', '#[cfg(test)] 测试段未被剥离');
  // 注释掉的预检调用同理：`#` 注释剥掉后不得再匹配。
  const fakeSh = '#!/usr/bin/env bash\n# node "$ROOT/scripts/test-frontend.mjs"\necho ok\n';
  hasNot(stripHashComments(fakeSh), 'node "$ROOT/scripts/test-frontend.mjs"', '`#` 注释未被剥离');
});

check('变异自测：删掉 branding.json 的交卡关键片段后断言必须变红', () => {
  if (BRANDING_SRC === null) throw new Error('缺少 branding.json，无法变异');
  // 先确认原文件是合格的：否则下面的「变红」可能只是因为原本就不合格。
  eq(answerHintProblems(BRANDING_SRC).length, 0, '原始 branding.json 的交卡指引本身就不合格');
  const mutated = BRANDING_SRC.replace('不要用 QQ 直接发文件', '');
  ok(mutated !== BRANDING_SRC, '变异失败：branding.json 里找不到「不要用 QQ 直接发文件」');
  ok(
    answerHintProblems(mutated).length > 0,
    '删掉交卡关键片段后检查却仍绿（断言没有真正读 branding.json）'
  );
  // 反向：只删掉文档片段时，文档检查必须变红（与 branding.json 解耦）。
  // 用 replaceAll：同一句在文档里可能出现多次（S6、文案表、修订记录），只删一处仍应判定合格。
  if (SPEC_SRC !== null) {
    const specMut = SPEC_SRC.replaceAll('不要用 QQ 直接发文件', '');
    ok(specMut !== SPEC_SRC, '变异失败：规格文档里找不到「不要用 QQ 直接发文件」');
    ok(
      answerHintDocProblems(specMut, 'docs/学生端交互规格.md').length > 0,
      '删掉规格文档的交卡片段后文档检查却仍绿'
    );
  }
});

check('变异自测：删掉服务端真实接线后断言必须变红', () => {
  eq(serverWiringProblems(SERVER_MAIN).length, 0, '原始源码本身就不合格：先修源码，再谈变异');
  const noSlot = SERVER_MAIN.replace(
    'ConnSlot::acquire(&app, peer)',
    'Some(_slot) = Some(()) /* 变异：删掉真实接线 */',
  );
  ok(noSlot !== SERVER_MAIN, '变异失败：找不到 ConnSlot::acquire 调用');
  ok(serverWiringProblems(noSlot).length > 0, '删掉连接槽位占用后断言仍绿（门禁没有看函数体）');

  const noPaperHook = SERVER_MAIN.replace('state_guard_hook::notify("paper")', '');
  ok(noPaperHook !== SERVER_MAIN, '变异失败：找不到取卷锁外观察点');
  ok(serverWiringProblems(noPaperHook).length > 0, '删掉取卷锁外观察点后断言仍绿');

  const noSealRestore = SERVER_MAIN.replace('student.sealed = restored.sealed', '');
  ok(noSealRestore !== SERVER_MAIN, '变异失败：找不到重登 sealed 恢复');
  ok(serverWiringProblems(noSealRestore).length > 0, '删掉 sealed 恢复后断言仍绿');
});

check('变异自测：只往注释里塞服务端标识符不影响断言（剥注释生效）', () => {
  // 往注释里塞满「已经接好」的假证据：连接槽位、锁外观察点、Retry-After、行数上限。
  const commented =
    SERVER_MAIN +
    '\n// ConnSlot::acquire(&app, peer) state_guard_hook::notify("paper") ' +
    'answer_parse::normalize student.sealed = restored.sealed Retry-After\n';
  eq(serverWiringProblems(commented).length, 0, '注释里的标识符不应被当真');
  hasNot(
    stripRustComments(commented),
    'ConnSlot::acquire(&app, peer) state_guard_hook::notify("paper")',
    '剥注释后不应留下注释内容',
  );
});

// ---------------------------------------------------------------- 发布预检接线（v1.13.1）
//
// 前端自测必须进发布预检，否则改文案/删接线的缺陷在本地 `preflight` 仍全绿。
// 用剥掉 `#` 注释后的脚本文本判断：把调用注释掉不算接入。

check('发布预检已接入前端自测（第 13 节，且调用未被注释）', () => {
  if (PREFLIGHT_CODE === null) throw new Error('缺少 scripts/preflight-release.sh');
  has(PREFLIGHT_CODE, 'head_ "13. 前端自测', '预检缺第 13 节标题');
  has(PREFLIGHT_CODE, 'node "$ROOT/scripts/test-frontend.mjs"', '预检未执行前端自测');
});

// ---------------------------------------------------------------- 汇总

/// 用例数基线：新增用例时上调；低于基线说明用例被删/整批跳过（AGENTS §3 禁止）。
const MIN_CHECKS = 77;
if (passed + failures.length < MIN_CHECKS) {
  failures.push([
    '用例数基线',
    `只运行了 ${passed + failures.length} 条用例，低于基线 ${MIN_CHECKS}（是否有用例被删/跳过？）`,
  ]);
}
const total = passed + failures.length;
console.log('');
console.log('前端自测：' + passed + '/' + total + ' 通过' + (failures.length ? '，' + failures.length + ' 失败' : ''));
if (failures.length) {
  for (const [name, msg] of failures) console.log('  ✗ ' + name + ' — ' + msg);
  process.exitCode = 1;
}
