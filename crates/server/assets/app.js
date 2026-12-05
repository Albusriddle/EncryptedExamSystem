// 网页端状态：paper 只在允许看到卷面时才有值（回看策略为「仅教师可查看原卷」时，
// 交卷后服务端不再下发卷面，这里切到「已交卷」页）。
let paper = null;
// 用无原型对象：qid 是题库里的字符串，若恰好叫 `__proto__` / `constructor`，
// 普通对象的赋值会静默失效（答案看起来"没保存"，判分却拿不到）。
let answers = Object.create(null);
let submitted = false;
let dirty = new Set();
/// 有「半填改错行」的题目：这些题暂不提交（服务端会 400），交卷前提示学生补全。
/// key 是 qid；值只有 true（删除即表示已填完/重新渲染）。
let incompleteByQid = Object.create(null);
let editable = true;
let serverOffset = 0;    // 服务端时间 - 本机时间（秒）
let endUnix = 0;
let editors = new Map(); // qid -> CodeMirror 实例
// 多选的已选项：qid -> Set(key)。不能拿答案字符串做子串匹配——选项 key 来自题库，
// 可能是多字符（`"AA"` 会被 `"AAB".includes` 误判成已选）。
let choices = new Map();
let reloginNeeded = false;
let me = null;            // 本次登录的学号（「已交卷」页要显示它）
let mySession = 0;        // 本次登录的场次（页面水印用）

const $ = (id) => document.getElementById(id);
function toast(text) { const t = $('toast'); t.textContent = text; t.classList.add('show'); setTimeout(() => t.classList.remove('show'), 2000); }
// 到点/负值不再显示「剩余 已结束」（v1.13.3 检视 UX P3-4）：倒计时归零由调用方
// 明确显示「已到结束时间，正在交卷…」，这里只负责把秒数格式化成人话。
function fmt(sec) { if (sec <= 0) return '0 秒'; const h = Math.floor(sec/3600), m = Math.floor(sec%3600/60), s = sec%60; return `${h? h+'时':''}${m}分${s}秒`; }
// 固定 HH:MM:SS（24 小时制）：`toLocaleTimeString()` 在 en-US 等 locale 下是
// 「11:10:55 PM」，与规格「已保存 HH:MM:SS」不符（v1.13.3 检视 P3-3）。
function fmtClock(date) {
  const p = (n) => String(n).padStart(2, '0');
  return `${p(date.getHours())}:${p(date.getMinutes())}:${p(date.getSeconds())}`;
}
function serverNow() { return Math.floor(Date.now()/1000 + serverOffset); }

// 统一把底层网络错误翻成人话：浏览器原文 `Failed to fetch` 对学生/监考都没有信息量。
// 「本机断网」与「连不上服务器」分开——前者让学生查自己的网，后者要举手找监考。
const NETWORK_ERR_TEXT = new Set(['无法连接服务器', '请求超时', '本机网络不可用']);
function netErrText(e) {
  const msg = String((e && e.message) || '');
  if (e && (e.name === 'TimeoutError' || e.name === 'AbortError')) return '请求超时';
  if (typeof navigator !== 'undefined' && navigator.onLine === false) return '本机网络不可用';
  if (/Failed to fetch|NetworkError|Load failed|network/i.test(msg)) return '无法连接服务器';
  return msg || '未知错误';
}

// 8 秒超时：网络黑洞/半开连接时 fetch 会挂几十秒，界面看起来「点了没反应」。
// 老浏览器没有 `AbortSignal.timeout` 就不带 signal（退回原行为，不报错）。
const API_TIMEOUT_MS = 8000;
function timeoutSignal(ms) {
  try {
    if (typeof AbortSignal !== 'undefined' && typeof AbortSignal.timeout === 'function') return AbortSignal.timeout(ms);
  } catch (_) { /* 不支持就不带超时 */ }
  return undefined;
}

async function api(path, opts = {}) {
  const init = { credentials: 'same-origin', headers: { 'Content-Type': 'application/json', 'X-EES-CSRF': '1' }, ...opts };
  if (!init.signal) { const sig = timeoutSignal(API_TIMEOUT_MS); if (sig) init.signal = sig; }
  const res = await fetch(path, init);
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const e = new Error(data.error || ('HTTP ' + res.status));
    e.status = res.status;
    // 429（保存限速）/503（封存中）会带 Retry-After（秒）：可重试路径据此决定退避时长，
    // 不要盲猜一个比服务端要求更短的间隔（v1.13.6 检视 P2-4）。
    const retryAfter = res.headers.get('Retry-After');
    if (retryAfter && Number.isFinite(Number(retryAfter)) && Number(retryAfter) > 0) {
      e.retryAfter = Number(retryAfter);
    }
    throw e;
  }
  return data;
}

// ---------------------------------------------------------------- 断线感知
// 交卷失败后横幅必须「常驻到重试成功」：原来失败只弹 2 秒 toast，学生不知道到底交上没交上，
// 这是考场里最容易引发恐慌与重复操作的一步。
let submitFailMsg = '';
function showSubmitRetry(on) { $('submitRetryBtn').classList.toggle('hidden', !on); }
// 上一次写进横幅的文本：读屏（`role=alert`）每次赋值都会播报，同样的句子不能
// 每 15 秒重播一遍（v1.13.3 检视 P3-4）。
let lastNetText = null;
function setNet(text) {
  const bar = $('net');
  // 交卷失败的原因没解决前，别被「保存成功」之类的 setNet('') 顺手抹掉横幅。
  const next = text || submitFailMsg || '';
  if (next === lastNetText) return;
  lastNetText = next;
  // 只改文本节点：直接写 bar.textContent 会把常驻的「重新登录/重试交卷」按钮一起抹掉，
  // 学生就失去了恢复入口（网络抖动一次就触发）。
  $('netText').textContent = next;
  bar.classList.toggle('show', !!next);
  // 底部横幅会盖住最后一行内容与 toast：给 body 让位（CSS 里 .has-net）。
  document.body.classList.toggle('has-net', !!next);
  if (!next) $('reloginBtn').classList.add('hidden');
}
window.addEventListener('online', () => { setNet(''); toast('网络已恢复'); retrySaveSoon(); });
window.addEventListener('offline', () => setNet('网络已断开：作答暂存在本页，恢复后会自动保存。请不要关闭页面。'));

// 会话失效（教师机重启 / 长时间无操作）：答案在服务端磁盘上，重登即可恢复。
// 不提示的话，页面只会一直显示「保存失败（登录已失效）」，学生不知道该怎么办。
function needRelogin() {
  if (reloginNeeded) return;
  reloginNeeded = true;
  // 先把「丢了几题」记下来：已保存的确实不会丢，但还没同步的那几题需要重作答，
  // 文案不能含糊成「答案都不会丢」。
  const lost = dirty.size;
  dirty.clear();
  // 会话已失效时「重试交卷」没有意义：清掉失败记忆，避免横幅文案被它串台。
  submitFailMsg = '';
  showSubmitRetry(false);
  const text = lost
    ? `登录已失效（教师机重启或会话过期）：已保存的答案不会丢；有 ${lost} 题还没同步，需要重新作答。`
    : '登录已失效（教师机重启或会话过期）：已保存的答案不会丢，请重新登录。';
  setNet(text);
  $('reloginBtn').classList.remove('hidden');
}

// ---------------------------------------------------------------- 登录
async function login() {
  $('loginMsg').textContent = '';
  const btn = $('loginBtn');
  const raw = $('sid').value.trim();
  try {
    if (!raw) throw new Error('请输入学号');
    const student_id = Number(raw);
    // 全角数字 `Number('２０２１')` 是 NaN：只说「请输入学号」学生不知道错在哪。
    if (!Number.isInteger(student_id) || student_id <= 0) {
      throw new Error('学号应为数字，例如 2021001（全角数字请切半角）');
    }
    const pin = $('pin').value.trim();
    // 请求期间禁用：连点会发两次登录请求，第二次可能撞上服务端限速。
    btn.disabled = true;
    btn.textContent = '登录中…';
    await api('/api/login', { method: 'POST', body: JSON.stringify({ student_id, pin: pin || null }) });
    apply(await api('/api/paper'));
    $('login').classList.add('hidden');
  } catch (e) {
    // 服务端校验错误（学号/PIN/时间窗）用原文；网络类错误翻成中文可行动提示。
    $('loginMsg').textContent = e.status ? e.message : netErrText(e);
  } finally {
    btn.disabled = false;
    btn.textContent = '登录';
  }
}

// 把 /api/paper 的结果落到界面上（登录、刷新、刚交卷都走这里）。
function apply(data) {
  $('login').classList.add('hidden');
  me = data.student_id;
  mySession = data.session_id || 0;
  setupWatermark(me, mySession);
  submitted = !!data.submitted;
  endUnix = data.end_unix || 0;
  serverOffset = (data.server_time || serverNow()) - Math.floor(Date.now()/1000);
  $('title').textContent = `学号 ${data.student_id} · 场次 #${data.session_id}`;
  if (!data.paper) {
    // 已交卷 + 策略不允许回看：不下发卷面，切到「已交卷」页。
    showDone(data.student_id, 'server');
    return;
  }
  paper = data.paper;
  answers = Object.assign(Object.create(null), data.answer_text || data.answers || {});
  // 重新渲染后「半填行」状态由 DOM 重新推导：清掉上一轮的标记，避免交卷时误报。
  incompleteByQid = Object.create(null);
  choices = new Map();
  $('done').classList.add('hidden');
  $('exam').classList.remove('hidden');
  // 已交卷但允许回看：只读展示，并说明处于回看模式。
  editable = !submitted;
  render();
  if (submitted) {
    lockAll();
    const note = $('note');
    note.classList.remove('hidden');
    note.textContent = '已交卷，当前为只读回看（到结束时间后自动收起）。';
  }
  updateClock();
}

/// 切到「已交卷」页。提交后会话 cookie 会立即失效（默认策略），
/// 此时再取 /api/paper 会 401 —— 所以这个页面必须能本地渲染。
function showDone(studentId, reason = 'submit') {
  // 状态与 UI 一起收敛，不靠调用方记得先置 submitted——漏一个就会出现
  // 「页面显示已交卷，但 beforeunload 还在拦、自动保存还在发」。
  submitted = true;
  editable = false;
  lockAll();
  if (tickTimer) { clearInterval(tickTimer); tickTimer = null; }
  if (pollTimer) { clearInterval(pollTimer); pollTimer = null; }
  clearResubmit(); // 已交卷后不该再冒出一个迟到的 /api/submit
  paper = null;
  answers = Object.create(null);
  choices = new Map();
  dirty.clear();
  $('exam').classList.add('hidden');
  $('done').classList.remove('hidden');
  const title = $('doneTitle');
  if (reason === 'monitor') title.textContent = '考试已终止';
  else if (reason === 'time') title.textContent = '考试已结束';
  else if (reason === 'submit') title.textContent = '已交卷';
  else title.textContent = '考试已结束';
  const who = studentId ? `学号 ${studentId} 的` : '';
  if (reason === 'monitor') {
    $('doneMsg').textContent = `监考老师已收卷，${who}答题卡已封存。`;
  } else if (reason === 'time') {
    $('doneMsg').textContent = `已到结束时间，${who}答题卡已封存。`;
  } else {
    $('doneMsg').textContent = `${who}答题卡已封存。`;
  }
}

// 只支持题库实际用到的 Markdown 子集：图片与围栏代码，其余按纯文本显示。
function renderStem(text) {
  const box = document.createElement('div');
  const parts = String(text || '').split(/```/);
  parts.forEach((part, i) => {
    if (i % 2 === 1) {
      const pre = document.createElement('pre'); pre.className = 'stem'; pre.textContent = part.replace(/^[\w+-]*\n/, ''); box.appendChild(pre);
      return;
    }
    const lines = part.split('\n');
    let buf = [];
    const flush = () => { if (buf.length) { const pre = document.createElement('pre'); pre.className = 'stem'; pre.textContent = buf.join('\n'); box.appendChild(pre); buf = []; } };
    for (const line of lines) {
      const m = line.match(/^\s*!\[([^\]]*)\]\((data:image\/(?:png|jpeg);base64,[^)]+)\)\s*$/);
      if (m) {
        flush();
        const img = document.createElement('img'); img.alt = m[1]; img.src = m[2]; img.style.maxWidth = '100%'; box.appendChild(img);
      } else { buf.push(line); }
    }
    flush();
  });
  return box;
}

// 选择题的选项列表：新格式在 body.options（带 key），旧格式是 item.options（字符串数组）。
function optionsOf(item) {
  const body = item.body || {};
  if (body.kind === 'options' && body.options && body.options.length) {
    return body.options.map(o => ({ key: String(o.key), text: o.text == null ? '' : String(o.text) }));
  }
  if (item.options && item.options.length) {
    return item.options.map((t, i) => ({ key: String.fromCharCode(65 + i), text: String(t) }));
  }
  return [];
}

// 题号旁显示的题库 ID：去掉空白/控制字符并限长，完整值放 title。
function displayId(id) {
  const text = String(id == null ? '' : id).replace(
    /[\s\u0000-\u001f\u007f\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g,
    '_'
  );
  const chars = Array.from(text);
  return chars.length > 40 ? `${chars.slice(0, 40).join('')}…` : text;
}

// 题目级输入/输出示例：与桌面端同一套字段（item.samples）。
function renderSamples(samples) {
  if (!Array.isArray(samples) || samples.length === 0) return null;
  const box = document.createElement('div');
  box.className = 'samples';
  samples.forEach((smp, i) => {
    const title = document.createElement('div');
    title.className = 'sample-title';
    title.textContent = `示例 ${i + 1}`;
    box.appendChild(title);
    for (const [label, value] of [['输入', smp && smp.input], ['输出', smp && smp.output]]) {
      const lab = document.createElement('div');
      lab.className = 'sample-label';
      lab.textContent = label;
      box.appendChild(lab);
      const pre = document.createElement('pre');
      const text = value == null ? '' : String(value);
      pre.className = text === '' ? 'sample-box empty' : 'sample-box';
      pre.textContent = text === '' ? '（空）' : text;
      box.appendChild(pre);
    }
  });
  return box;
}

function render() {
  // 旧实例必须还原成 textarea 再扔掉：否则每换一次卷（apply）都会攒下一批脱离 DOM 的
  // CodeMirror 实例，长场次里会一直吃内存。
  editors.forEach(cm => { try { cm.toTextArea(); } catch (_) { /* 已经不在 DOM 里就算了 */ } });
  editors.clear();
  // 不往 DOM 里塞 HTML 字符串（哪怕只是置空）：CSP 与「不拼 HTML」的规矩统一成一种写法，
  // 也免得下次有人顺手往这里拼字符串。
  const box = $('questions'); while (box.firstChild) box.removeChild(box.firstChild);
  let n = 0;
  for (const sec of paper.sections) {
    const h = document.createElement('h2'); h.textContent = sec.title; h.style.fontSize = '16px'; h.style.margin = '18px 0 6px'; box.appendChild(h);
    for (const item of sec.items) {
      n++;
      const q = document.createElement('div'); q.className = 'card q';
      const no = document.createElement('div'); no.className = 'qno'; no.textContent = `${n}. （${item.score} 分）`;
      const qid = document.createElement('span'); qid.className = 'qid'; qid.textContent = `#${displayId(item.id)}`; qid.title = `题库编号：${item.id}（${sec.title}）`; no.appendChild(qid);
      q.appendChild(no);
      q.appendChild(renderStem(item.stem));
      const samples = renderSamples(item.samples);
      if (samples) q.appendChild(samples);
      const body = item.body || {};
      const opts = optionsOf(item);
      if (opts.length && (item.qtype === 'single' || item.qtype === 'multiple' || item.qtype === 'judge')) {
        q.appendChild(renderChoices(item, opts));
      } else {
        if (body.kind === 'options' && body.options && body.options.length) {
          const ol = document.createElement('pre'); ol.className = 'stem';
          ol.textContent = body.options.map(o => `${o.key}. ${o.text}`).join('\n');
          q.appendChild(ol);
        } else if (body.kind === 'template') {
          const pre = document.createElement('pre'); pre.className = 'stem'; pre.textContent = body.template || ''; q.appendChild(pre);
        } else if (body.kind === 'code' && body.code) {
          const pre = document.createElement('pre'); pre.className = 'stem'; pre.textContent = body.code.join('\n'); q.appendChild(pre);
        } else if (item.options && item.options.length) {
          const ol = document.createElement('pre'); ol.className = 'stem'; ol.textContent = item.options.map((o, i) => `${String.fromCharCode(65+i)}. ${o}`).join('\n'); q.appendChild(ol);
        }
        // 必须先入 DOM 再初始化 CodeMirror：`CodeMirror.fromTextArea` 内部要用
        // `textarea.parentNode.insertBefore`，textarea 还没挂载时会抛 TypeError，
        // 导致整页渲染中断（v1.4.11–v1.5.1 的代码题空白就是这么来的）。
        const widget = renderText(item);
        q.appendChild(widget);
        if (item.qtype === 'code') {
          const ta = widget.querySelector('textarea');
          if (ta) initCodeEditor(ta, item);
        }
      }
      box.appendChild(q);
    }
  }
}

// ② 选择题控件：单选/判断用 radio，多选用 checkbox；答案写成 "B" / "AC"（与判分口径一致）。
function renderChoices(item, opts) {
  const wrap = document.createElement('div'); wrap.className = 'choice';
  const multi = item.qtype === 'multiple';
  const current = String(answers[item.id] || '').toUpperCase();
  const picked = pickedSet(item, opts);
  // 把 input 按 options 下标存下来：选项 key 来自题库，可能含引号/方括号，
  // 拼进 querySelector 会抛异常（那题就静默没法多选了）。
  const inputs = [];
  for (const o of opts) {
    const label = document.createElement('label');
    const input = document.createElement('input');
    input.type = multi ? 'checkbox' : 'radio';
    input.name = 'q-' + item.id;
    input.value = o.key;
    input.checked = multi ? picked.has(o.key) : current === o.key;
    input.disabled = !editable;
    input.addEventListener('change', () => {
      if (multi) {
        const keys = opts.filter((_, i) => inputs[i].checked).map(x => x.key).sort();
        picked.clear();
        keys.forEach(k => picked.add(k));
        setAnswer(item.id, keys.join(''));
      } else {
        setAnswer(item.id, o.key);
      }
    });
    inputs.push(input);
    const span = document.createElement('span');
    span.textContent = `${o.key}. ${o.text}`;
    label.appendChild(input); label.appendChild(span); wrap.appendChild(label);
  }
  return wrap;
}

/// 某题已选中的选项 key 集合（多选回显用）。
///
/// 优先用内存里的集合（本次作答期间的权威状态）；首次渲染时从服务端答案回显：
/// 单字符 key 直接按字符拆，多字符 key 退化为「包含」匹配（只用于显示）。
function pickedSet(item, opts) {
  if (choices.has(item.id)) return choices.get(item.id);
  const raw = String(answers[item.id] || '').toUpperCase();
  const set = new Set();
  const allSingle = opts.every(o => o.key.length === 1);
  if (allSingle) {
    for (const ch of raw) if (opts.some(o => o.key === ch)) set.add(ch);
  } else {
    for (const o of opts) if (raw.includes(o.key.toUpperCase())) set.add(o.key);
  }
  choices.set(item.id, set);
  return set;
}

/// 填空/改错：**结构化输入**（与桌面端一致：填空每空一格、改错每处「行号 + 改为」）。
///
/// 为什么不再用一个自由文本框：格式只写在 placeholder 里，学生一输入就看不到；服务端
/// 按「行号 + 代码」解析，格式写错会被静默判 0 分（v1.13.3 检视 P1-3 / UX P1-2）。
/// 结构化之后格式错误在界面上不可达；旧题库没有 `blank_count` 时退回 textarea，
/// 但格式说明改成**常驻**小字，并在提交前做格式校验。
function blankMarker(index) {
  const marks = '①②③④⑤⑥⑦⑧⑨⑩⑪⑫⑬⑭⑮⑯⑰⑱⑲⑳';
  return index < marks.length ? marks[index] : `(${index + 1})`;
}

function splitLines(text) { return String(text == null ? '' : text).split('\n'); }
/// 填空回显 → 每空一个字符串（服务端 `answer_text` 就是按行拼的）。
function decodeFillParts(text) { return splitLines(text); }
function encodeFillParts(parts) { return parts.join('\n'); }
/// 改错回显（「3 return x*x;」每行一条）→ { line, answer }。
function decodeFixRows(text) {
  return String(text == null ? '' : text)
    .split('\n')
    .filter((line) => line.trim() !== '')
    .map((line) => {
      const byColon = line.match(/^\s*(\d+)\s*[：:]\s*(.*)$/);
      const bySpace = line.match(/^\s*(\d+)\s+(.*)$/);
      const m = byColon || bySpace;
      return m ? { line: m[1], answer: m[2] } : { line: '', answer: line.trim() };
    });
}
/// 改错行的填写状态（纯函数；编码与「未完成」提示共用同一判定）。
///
/// - `empty`：两个框都空（未作答的行，不参与编码）
/// - `complete`：行号与改正代码都有；单行代码允许省略行号（与服务端唯一例外一致）
/// - `incomplete`：只填了一半——**绝不提交**：服务端对半填行严格 400，逐键自动保存
///   会因此稳定闪「保存失败」红条（v1.13.6 检视 P1-5）。
function fixRowState(row, allowUnnumbered) {
  const line = String(row == null || row.line == null ? '' : row.line).trim();
  const answer = String(row == null || row.answer == null ? '' : row.answer);
  if (!line && !answer.trim()) return 'empty';
  if (line && answer.trim()) return 'complete';
  if (!line && answer.trim() && allowUnnumbered) return 'complete';
  return 'incomplete';
}
/// 只编码**已填完**的改错行；半填行留给界面显示「未完成」，由填完后自动保存。
function encodeFixRows(rows, opts) {
  const allowUnnumbered = !!(opts && opts.allowUnnumbered);
  return rows
    .filter((row) => fixRowState(row, allowUnnumbered) === 'complete')
    .map((row) => {
      const line = String(row.line == null ? '' : row.line).trim();
      const answer = String(row.answer == null ? '' : row.answer);
      // 行号为空时只存答案：仅单行代码允许（服务端会明确拒绝其它情况，不会静默 0 分）。
      return line ? `${line} ${answer}` : answer;
    })
    .join('\n');
}
/// 是否存在半填的改错行（有的话这一题先不保存，等填完再发）。
function fixRowsIncomplete(rows, opts) {
  const allowUnnumbered = !!(opts && opts.allowUnnumbered);
  return rows.some((row) => fixRowState(row, allowUnnumbered) === 'incomplete');
}

function renderText(item) {
  const body = item.body || {};
  const count = Number(body.blank_count || 0);
  const codeLen = Array.isArray(body.code) ? body.code.length : 0;
  const box = document.createElement('div');
  box.className = 'answer-box';
  const hint = document.createElement('div');
  hint.className = 'fmt-hint muted';
  // 事件监听在输入框都建好、`sync` 定义之后再统一绑定（`sync` 要引用全部输入框）。
  const inputEls = [];
  const addInput = (row, extraClass, placeholder, ariaLabel) => {
    const input = document.createElement('input');
    input.type = 'text';
    input.className = 'answer-input' + (extraClass ? ' ' + extraClass : '');
    input.placeholder = placeholder || '';
    // 可访问名称不能只靠 placeholder（输入后消失、读屏也不稳定）：
    // 每个框明确说明「第几个空 / 第几处行号 / 第几处改为」（v1.13.6 检视 P3）。
    if (ariaLabel) input.setAttribute('aria-label', ariaLabel);
    input.autocomplete = 'off';
    input.spellcheck = false;
    input.disabled = !editable;
    inputEls.push(input);
    row.appendChild(input);
    return input;
  };
  const bindInputs = (sync) => {
    inputEls.forEach((input) => input.addEventListener('input', sync));
    if (hint.textContent) box.appendChild(hint);
    return box;
  };
  if (item.qtype === 'fill' && count > 0) {
    hint.textContent = '每空一格，按 ①②③ 顺序填写（自动保存）';
    const parts = decodeFillParts(answers[item.id] || '');
    const inputs = [];
    for (let k = 0; k < count; k += 1) {
      const row = document.createElement('div');
      row.className = 'structured-row';
      row.setAttribute('role', 'group');
      row.setAttribute('aria-label', `第 ${k + 1} 空`);
      const label = document.createElement('span');
      label.className = 'blank-marker';
      label.textContent = blankMarker(k);
      label.setAttribute('aria-hidden', 'true');
      row.appendChild(label);
      inputs.push(addInput(row, 'fill-input', '作答', `第 ${k + 1} 空`));
      const input = inputs[inputs.length - 1];
      input.value = parts[k] == null ? '' : parts[k];
      box.appendChild(row);
    }
    return bindInputs(() => {
      if (!editable) return;
      setAnswer(item.id, encodeFillParts(inputs.map((input) => input.value)));
    });
  } else if (item.qtype === 'fix' && count > 0) {
    hint.textContent = '每处填「行号」与「改正后的代码」；行号按代码左侧从 1 数，空行也算（自动保存）';
    const allowUnnumbered = count === 1 && codeLen <= 1;
    const rows = decodeFixRows(answers[item.id] || '');
    const pairs = [];
    for (let k = 0; k < count; k += 1) {
      const row = document.createElement('div');
      row.className = 'structured-row';
      row.setAttribute('role', 'group');
      row.setAttribute('aria-label', `第 ${k + 1} 处修改`);
      const label = document.createElement('span');
      label.className = 'fix-marker';
      label.textContent = `第 ${k + 1} 处：`;
      label.setAttribute('aria-hidden', 'true');
      row.appendChild(label);
      const lineInput = addInput(row, 'fix-line', '行号', `第 ${k + 1} 处行号`);
      // 行号是判分键：手机上给数字键盘，减少「第2行」这类输入（服务端仍严格校验）。
      lineInput.setAttribute('inputmode', 'numeric');
      const answerInput = addInput(row, 'fix-answer', '改为', `第 ${k + 1} 处改为`);
      const incomplete = document.createElement('span');
      incomplete.className = 'row-state';
      incomplete.setAttribute('role', 'status');
      row.appendChild(incomplete);
      const current = rows[k] || { line: '', answer: '' };
      lineInput.value = current.line;
      answerInput.value = current.answer;
      pairs.push([lineInput, answerInput, incomplete]);
      box.appendChild(row);
    }
    const sync = () => {
      if (!editable) return;
      const rowValues = pairs.map((pair) => ({ line: pair[0].value, answer: pair[1].value }));
      let hasIncomplete = false;
      pairs.forEach((pair, index) => {
        const state = fixRowState(rowValues[index], allowUnnumbered);
        if (state === 'incomplete') hasIncomplete = true;
        pair[2].textContent =
          state === 'incomplete'
            ? String(rowValues[index].line).trim()
              ? '未完成：请填「改为」'
              : '未完成：请填行号'
            : '';
      });
      if (hasIncomplete) {
        // 半填行不提交：服务端对「2 」这类输入会 400，逐键自动保存会稳定闪失败横幅。
        // 先记下来（交卷前会提示补全），填完后下一次 input 自然恢复保存。
        incompleteByQid[item.id] = true;
        return;
      }
      delete incompleteByQid[item.id];
      setAnswer(item.id, encodeFixRows(rowValues, { allowUnnumbered }));
    };
    return bindInputs(sync);
  } else {
    // 旧题库（没有 blank_count）或问答/代码题：普通文本框 + **常驻**格式说明。
    const ta = document.createElement('textarea');
    ta.dataset.qid = item.id;
    ta.value = answers[item.id] || '';
    ta.disabled = !editable;
    if (item.qtype === 'code') ta.className = 'code';
    ta.placeholder = item.qtype === 'code' ? '在此编写代码（自动保存）' : '在此作答（自动保存）';
    ta.addEventListener('input', () => setAnswer(item.id, ta.value));
    if (item.qtype === 'fill') {
      hint.textContent = '每个空一行，按 ①②③ 顺序填写（自动保存）';
    } else if (item.qtype === 'fix') {
      hint.textContent = '每行一条：行号 改正后的代码，例如「3 return x*x;」（自动保存）';
    }
    box.appendChild(ta);
  }
  if (hint.textContent) box.appendChild(hint);
  return box;
}

/// 提交前的格式自检（纯函数，返回「第 N 题…」的人类可读问题列表）。
///
/// 为什么拆成纯函数：学生端规格把「提交前列出格式问题」写成可验收行为，但旧实现
/// 读全局变量，node 测试无法执行；这里让 `answerFormatProblems()` 只做取数。
///
/// 覆盖两种输入：
/// - 结构化输入（`blank_count > 0`）：值由界面生成，只有「半填行被拦下」这类情况才命中；
/// - 旧题库 textarea（`blank_count <= 0`）：旧实现直接 `continue` 跳过，等于对唯一会产生
///   自由文本的路径**从不校验**（v1.13.6 检视 P3）。旧包用宽松规则：改错每行必须以
///   行号开头（单行代码除外，与服务端唯一例外一致）。
function formatProblems(paperValue, answersMap, incompleteMap) {
  const problems = [];
  if (!paperValue || !paperValue.sections) return problems;
  let number = 0;
  for (const section of paperValue.sections) {
    for (const item of section.items) {
      number += 1;
      const body = item.body || {};
      const count = Number(body.blank_count || 0);
      const raw = (answersMap && answersMap[item.id]) || '';
      // 半填的改错行不会进 answers（前端不提交），但必须提示——否则学生以为已保存。
      if (incompleteMap && incompleteMap[item.id]) {
        problems.push(`第 ${number} 题（改错）有未填完的修改（只填了行号或只填了改正代码），请补全后再交卷`);
      }
      if (item.qtype !== 'fill' && item.qtype !== 'fix') continue;
      const rows = String(raw == null ? '' : raw)
        .split('\n')
        .filter((line) => line.trim() !== '');
      const codeLen = Array.isArray(body.code) ? body.code.length : 0;
      if (item.qtype === 'fill') {
        if (count > 0 && rows.length > count) {
          problems.push(`第 ${number} 题（填空）写了 ${rows.length} 行，本题只有 ${count} 个空`);
        }
        continue;
      }
      const seen = new Set();
      for (const row of rows) {
        const m = row.match(/^\s*(\d+)\s*[：:\s]\s*(.*)$/);
        if (!m) {
          // 单行代码允许省略行号（服务端唯一例外）；其余（含旧包）必须写行号。
          if (!(count <= 1 && codeLen <= 1)) problems.push(`第 ${number} 题（改错）有一行没写行号`);
          continue;
        }
        const no = Number(m[1]);
        if (codeLen > 0 && (no < 1 || no > codeLen)) {
          problems.push(`第 ${number} 题（改错）行号 ${no} 超出 1–${codeLen}`);
        }
        if (seen.has(no)) problems.push(`第 ${number} 题（改错）第 ${no} 行写了两次`);
        seen.add(no);
        if (!m[2].trim()) problems.push(`第 ${number} 题（改错）有一行缺少改正后的代码`);
      }
      if (count > 0 && rows.length > count) {
        problems.push(`第 ${number} 题（改错）写了 ${rows.length} 处，本题只有 ${count} 处`);
      }
    }
  }
  return problems;
}
function answerFormatProblems() {
  return formatProblems(paper, answers, incompleteByQid);
}

/// 在 textarea **已经挂到 DOM 之后**初始化 CodeMirror。
function initCodeEditor(ta, item) {
  if (!window.CodeMirror) return;
  const lang = (item.code_languages && item.code_languages[0]) || '';
  // 没有语言或未知语言时也给 C 系高亮：至少比纯黑文本更容易读；
  // Python 单独用 python mode。
  const mode = lang === 'python' ? 'python' : 'text/x-csrc';
  const cm = CodeMirror.fromTextArea(ta, {
    lineNumbers: true,
    gutters: ['CodeMirror-linenumbers'],
    mode,
    indentUnit: 4,
    tabSize: 4,
    lineWrapping: false,
    readOnly: !editable,
  });
  cm.setSize('100%', '260px');
  // 初始化时 #exam 刚从 hidden 切出来，字体/行高可能还没稳定；下一帧 refresh
  // 让行号槽重新测量，避免行号与代码错位。
  requestAnimationFrame(() => cm.refresh());
  cm.on('change', () => { if (editable) setAnswer(item.id, cm.getValue()); });
  editors.set(item.id, cm);
}

function setAnswer(qid, value) {
  if (!editable) return;
  answers[qid] = value;
  dirty.add(qid);
  scheduleSave();
}

// ---------------------------------------------------------------- 保存（含重试）
let saveTimer = null;
let retryTimer = null;
let retryDelay = 2000;
// 在途保存：同一时刻只允许一批。交卷要等它落地，否则「防抖已触发、PUT 还在飞」
// 的那一刻点交卷，服务端快照里会缺最后一题（随后那次 PUT 收到 409 被丢弃）。
let saving = null;
function scheduleSave() { if (submitted || !editable) return; clearTimeout(saveTimer); saveTimer = setTimeout(saveDirty, 600); }

async function saveDirty() {
  // 先看在途的那批：即使 dirty 已被它清空，也必须等它结束（它可能失败）。
  if (saving) return saving;
  if (submitted || !editable || !dirty.size) return true;
  saving = doSaveDirty();
  try { return await saving; } finally { saving = null; }
}

async function doSaveDirty() {
  const items = [...dirty]; dirty.clear();
  let skippedIncomplete = 0;
  try {
    for (const qid of items) {
      // 改错题有半填行（行号/代码只填了一个）时整题暂不提交：服务端严格 400，
      // 逐键自动保存会稳定闪「保存失败」红条（v1.13.6 检视 P1-5）。填完后下一次
      // input 会重新触发保存；题内已有可见的「未完成」提示。
      if (incompleteByQid[qid]) { dirty.add(qid); skippedIncomplete += 1; continue; }
      await api('/api/answer', { method: 'PUT', body: JSON.stringify({ qid, value: answers[qid] || '' }) });
    }
    retryDelay = 2000;
    $('saveState').textContent = skippedIncomplete
      ? '有未填完的改错行：填完后自动保存'
      : '已保存 ' + fmtClock(new Date());
    setNet('');
    return true;
  } catch (e) {
    // 失败就把这些题放回队列并退避重试；网络断时不要刷屏。
    items.forEach(q => dirty.add(q));
    $('saveState').textContent = '保存失败：' + netErrText(e);
    if (e.status === 401) { needRelogin(); return false; }
    if (e.status === 409) {
      // 服务端已到点自动收卷：这一批答案不会再被接受，直接切「已交卷」页并说明原因。
      submitted = true;
      lockAll();
      setNet('');
      showDone(me, terminationReason());
      toast('答题卡已被封存，考试已结束');
      return false;
    }
    // 429（保存限速）/408（慢客户端超时）/503（正在封存）都是**可重试**的：
    // 旧实现按「4xx 一律确定性失败」处理，自动重试链直接断掉、横幅永久挂在页面上
    //（v1.13.6 检视 P2-4）。429/503 若带 Retry-After 就按服务端要求的时间等。
    if (e.status === 429 || e.status === 408 || e.status === 503) {
      const waitMs = e.retryAfter ? Math.min(e.retryAfter * 1000, 20000) : 0;
      const why = e.status === 429 ? '服务器限速' : e.status === 408 ? '请求超时' : '答题卡正在封存';
      setNet(`保存暂时没成功（${why}）：作答还在这台电脑上，正在自动重试；请不要关闭页面。`);
      retrySaveSoon(waitMs);
      return false;
    }
    // 其余 4xx（413 单题超限、400 格式、403 无权限）是确定性错误：
    // 重试永远不会成功，只会刷屏并让学生以为「在重试、马上就好」。
    if (e.status && e.status >= 400 && e.status < 500) {
      const advice = e.status === 413
        ? '请把答案改短后重试。'
        : e.status === 400
          ? '请按题内格式说明改好后重试。'
          : '请报告监考。';
      setNet(`这一题保存不了（${e.message}）：${advice}`);
      return false;
    }
    // 服务端挂了与断网对学生的观感一样：必须显式告诉他「答案还在，正在重试」。
    setNet('保存失败（' + netErrText(e) + '）：作答暂存在本页，正在自动重试；请不要关闭页面。');
    retrySaveSoon(0);
    return false;
  }
}

/// 安排一次保存重试；`minWaitMs` 来自服务端 `Retry-After`（429/503），至少等这么久。
function retrySaveSoon(minWaitMs) {
  if (retryTimer || submitted) return;
  const explicit = Number(minWaitMs) > 0 ? minWaitMs : 0;
  const wait = Math.max(retryDelay, explicit);
  retryTimer = setTimeout(() => { retryTimer = null; saveDirty(); }, wait);
  retryDelay = Math.min(retryDelay * 2, 20000);
}

// ---------------------------------------------------------------- 时钟（本地倒计时，轮询只校偏移）
let pollTimer = null;
let tickTimer = null;
/// 轮询/切前台监听是否已注册：`showDone()` 会清掉 `pollTimer`，交卷成功后
/// `apply(await /api/paper)` 会再进 `updateClock()`——旧实现只看 `!pollTimer`，
/// 于是每进一次就多注册一个 `visibilitychange` 监听，切回标签页时并发多次 `/api/time`
///（v1.13.3 检视 P3-8）。监听器整个页面生命周期只需要一份。
let pollListenersBound = false;
// 到点自动交卷的退避：原来每秒重试一次，断网时会把日志/网络刷爆。
let autoSubmitDelay = 2000;
let autoSubmitAt = 0;
/// 服务端说已封存时，区分「监考收卷」与「到点自动收卷」。
function terminationReason() {
  if (endUnix && serverNow() < endUnix) return 'monitor';
  return 'time';
}

/// 已交卷回看页是否已到「收起」时刻（纯函数，便于单测/排查）。
///
/// 只有「已交卷 + 配置了结束时间 + 已到点」三者同时成立才收起：未交卷的到点由
/// 下面的自动交卷分支处理；没有结束时间（endUnix=0）的场次不存在「到点」。
function reviewExpired(isSubmitted, nowUnix, endUnixValue) {
  return !!(isSubmitted && endUnixValue && nowUnix >= endUnixValue);
}

function updateClock() {
  const tick = () => {
    const remaining = endUnix ? endUnix - serverNow() : 0;
    // 到点瞬间不再显示「剩余 已结束」：直接说明「正在交卷」（v1.13.3 检视 UX P3-4）。
    $('clock').textContent = endUnix
      ? (remaining <= 0 ? '已到结束时间，正在交卷…' : '剩余 ' + fmt(remaining))
      : '';
    // 已交卷但允许回看（review=free）：到点必须收起卷面，不能停在只读回看页上继续看题。
    // 服务端结束后会吊销会话，留在回看页既不符合「考后不再看题」，15 s 轮询还会反复
    // 提示「登录已失效」。终态复用 showDone 的到点分支（标题「考试已结束」）。
    if (reviewExpired(submitted, serverNow(), endUnix)) {
      // 终态页不该还挂着「登录已失效/与服务器断开」横幅：收回看时顺手清掉。
      setNet('');
      showDone(me, 'time');
      return;
    }
    if (endUnix && remaining <= 0 && !submitted && Date.now() >= autoSubmitAt) {
      autoSubmitAt = Date.now() + autoSubmitDelay;
      autoSubmitDelay = Math.min(autoSubmitDelay * 2, 20000);
      submit(true);
    }
  };
  tick();
  if (!tickTimer) tickTimer = setInterval(tick, 1000);
  if (!pollTimer) {
    pollTimer = setInterval(pollServer, 15000);
    // 切回标签页时立即查一次：监考刚收卷时不要让学生再多等一个 15 s 周期。
    // 监听器只注册一次（见 `pollListenersBound`）。
    if (!pollListenersBound) {
      pollListenersBound = true;
      document.addEventListener('visibilitychange', () => {
        if (!document.hidden && !submitted) pollServer();
      });
    }
  }
}

// 连续失败次数：偶发一次抖动不该打断学生，连续 2 次（约 30 s）才提示。
let pollFails = 0;
async function pollServer() {
  try {
    const t = await api('/api/time');
    pollFails = 0;
    // 服务端有本轮累计切屏次数（含换设备/刷新前的历史），比本地计数更权威。
    if (typeof t.switches === 'number') showSwitchCount(t.switches);
    serverOffset = (t.server_time || serverNow()) - Math.floor(Date.now()/1000);
    if (t.end_unix) endUnix = t.end_unix;
    // 服务端字段缺失时保持现状（不要因为 undefined 就误判）。
    if (t.submitted === true && !submitted) {
      const reason = terminationReason();
      submitted = true;
      lockAll();
      setNet('');
      showDone(me, reason);
      toast(reason === 'monitor'
        ? '监考老师已收卷，考试已终止'
        : '已到结束时间，答题卡已封存');
      return;
    }
    // 只有「没有待保存的题」时才清横幅：否则会把「保存失败，正在重试」的提示
    // 在 15 秒后悄悄抹掉，学生以为已经存上了。
    // 有 503 退避在跑时别清横幅：那条「答题卡正在封存，请不要关闭页面」正是
    // 学生此刻最需要看到的提示，被 15 s 轮询抹掉会让人以为已经交上了。
    if (!dirty.size && !resubmitTimer) setNet('');
  } catch (e) {
    // 轮询失败不回退本地计时：断线时学生更需要看到剩余时间。
    if (e && e.status === 401) { needRelogin(); return; }
    pollFails += 1;
    if (pollFails >= 2 && !dirty.size && !resubmitTimer && !reloginNeeded) {
      // 与 navigator.onLine 的「本机断网」区分：这条是「本机有网、连不上服务器」。
      setNet('与服务器断开，正在重试（作答还在本页，恢复后会自动保存）。请不要关闭页面。');
    }
  }
}

function lockAll() {
  editable = false;
  document.querySelectorAll('textarea, input.answer-input').forEach(t => t.disabled = true);
  document.querySelectorAll('.choice input').forEach(i => i.disabled = true);
  $('submitBtn').disabled = true;
  editors.forEach(cm => cm.setOption('readOnly', true));
}

// ---------------------------------------------------------------- 交卷
let submitting = false;
// 服务端在「已收卷但答题卡还没写盘」的那几毫秒~几十毫秒窗口里会回 503
// （到点 sweep 与手动交卷撞在一起）。这时**不能**当成交卷成功：卡可能随后回滚，
// 学生却已经看到「已交卷」；也不能当成交卷失败：什么都没坏，只是要等一下。
// 所以单独一条退避重试路径，成功前不置 submitted、不切页、不弹「交卷失败」。
let resubmitTimer = null;   // 待触发的重试（同一时刻只允许一个）
let resubmitDelay = 2000;   // 2 s → 20 s 指数退避
let resubmitAuto = false;   // 记住这次是「到点自动」还是「手动」：重试时别弹 confirm
async function submit(auto = false, skipConfirm = false) {
  if (submitted || submitting) return;
  // 退避期内：学生再点、或 updateClock 每秒调一次，都直接返回（避免并发提交）。
  // `resubmitTimer` 是唯一真相：存在就代表「已排好一次重试」，不再接受新的交卷请求。
  if (resubmitTimer) return;
  // `skipConfirm` 只给 503 退避后的重试用：学生已经在第一次点交卷时确认过了，
  // 每 2–20 秒再弹一次「确定交卷吗」会让人以为页面出问题。
  if (!auto && !skipConfirm && !confirm('交卷后不可再修改，确定交卷吗？')) return;
  submitting = true;
  const submitBtn = $('submitBtn');
  submitBtn.disabled = true;
  submitBtn.textContent = '正在交卷…';
  try {
    // 先把在途/未发的作答落地。保存失败时**不能默默拦死**：到点自动收卷仍会
    // 封存已保存的部分，学生如果坚持要交（比如断网且时间快到了），要给他一条路，
    // 但必须明确告知「这几题不会进卡」。
    const saved = await saveDirty();
    // 保存时吃到 409 说明服务端已经到点/被监考收卷：`doSaveDirty` 已经切了终态页，
    // 这里必须提前返回——旧实现会继续 POST /api/submit 成功，再用「已交卷」标题
    // 覆盖掉「考试已结束」（v1.13.3 检视 W-P2-1）。
    if (submitted) return;
    if (!saved && !submitted) {
      if (auto) return; // 到点自动交卷：断网横幅已在提示，等退避后再试
      const pending = dirty.size;
      const go = confirm(`还有 ${pending} 题没有保存成功，交卷后这些答案不会进答题卡。仍要交卷吗？`);
      if (!go) return;
    }
    // 提交前格式自检：命中时不静默，逐条列出来让学确认（只影响旧题库 textarea /
    // 手工改 DOM 的情况；结构化输入下基本不可能命中）。
    if (!auto) {
      const problems = answerFormatProblems();
      if (problems.length) {
        const shown = problems.slice(0, 6).join('\n');
        const more = problems.length > 6 ? `\n…等 ${problems.length} 处` : '';
        if (!confirm(`以下作答格式可能被判 0 分：\n${shown}${more}\n仍要交卷吗？`)) return;
      }
    }
    await api('/api/submit', { method: 'POST', body: '{}' });
    // 交卷 API 一旦返回成功，状态就钉死：后面任何复查失败都不代表「交卷失败」。
    // 也要顺手清掉 503 退避状态（上一次 503 的定时器可能还挂着）。
    clearResubmit();
    submitted = true;
    // 成功即解除「交卷失败」常驻态，否则「已交卷」页上还挂着重试提示。
    submitFailMsg = '';
    showSubmitRetry(false);
    // 到点自动交卷必须显示「考试已结束」，与主动交卷的「已交卷」区分（W-P2-1）。
    toast(auto ? '已到结束时间，答题卡已封存' : '已交卷');
    showDone(me, auto ? 'time' : 'submit');
    // 503 退避期间挂着的「正在封存…」横幅必须收掉：否则「已交卷」页上还写着
    // 「请不要关闭页面，稍后会自动重试」，学生会以为没交上。
    setNet('');
    // 尽力而为：允许回看时用服务端卷面替换「已交卷」页（默认策略下会话已失效，
    // 这里会 401，属正常）。
    try {
      apply(await api('/api/paper'));
    } catch (e) {
      console.warn('交卷后复查卷面失败（不影响已交卷）', e);
    }
  } catch (e) {
    if (e.status === 401) { needRelogin(); }
    else if (e.status === 503) {
      // 正在封存：既不是成功也不是失败。置 submitted / showDone 都是错的（卡还没写盘）。
      scheduleResubmit(auto);
    } else {
      // 交卷失败是本页最需要「不消失」的提示：横幅常驻 + 提供重试按钮 + 明确叫学生举手。
      submitFailMsg = '交卷失败（' + netErrText(e) + '）：答题卡尚未封存。请点「重试交卷」；若反复失败，请立即举手告诉监考。';
      showSubmitRetry(true);
      setNet(submitFailMsg);
      toast('交卷失败，请重试或举手告诉监考');
    }
  } finally {
    submitting = false;
    // 成功时 showDone/lockAll 会保持禁用；失败要把按钮还给学生（他可能想重试）。
    if (!submitted) { submitBtn.disabled = false; submitBtn.textContent = '交卷'; }
  }
}

/// 收到 503（正在封存）后安排一次退避重试。
///
/// 手动与到点自动共用这条路径；`auto` 要原样带过去，否则重试会弹出
/// 「确定交卷吗？」——到点自动交卷不该问学生任何问题。
function scheduleResubmit(auto) {
  resubmitAuto = auto;
  // 横幅一直显示到成功为止：学生这时最需要知道「还没交上，但别关页面」。
  // 503 来自服务端「封存进行中」，与网络无关——旧文案说「网络恢复后会自动重试」
  // 因果错误，会让学生以为是自己网络问题（v1.13.3 检视 UX P3-5）。
  setNet('答题卡正在封存：请不要关闭页面，稍候自动重试交卷。');
  if (resubmitTimer) return; // 已经排好一次，别叠加
  const wait = resubmitDelay; // 用**本次**的退避值当等待时长，再翻倍给下一次
  resubmitDelay = Math.min(resubmitDelay * 2, 20000);
  toast('正在封存答题卡，请稍候…');
  resubmitTimer = setTimeout(() => {
    resubmitTimer = null;
    if (submitted) return;
    submit(resubmitAuto, true); // 已确认过，重试不再弹确认框
  }, wait);
}

/// 成功（或用户已进入别的终态）时清掉退避状态，避免留下一个迟到的重试。
function clearResubmit() {
  if (resubmitTimer) { clearTimeout(resubmitTimer); resubmitTimer = null; }
  resubmitDelay = 2000;
}

// ---------------------------------------------------------------- 内容防护（水印/复制/打印）
//
// 先说不做什么：网页端**挡不住**操作系统截图、录屏、DevTools 与「查看网页源代码」。
// 这里的三件事是「提高随手外传的成本 + 让外传内容可追溯到人」：
//   1. 水印：学号 + 场次 + 实时时间，平铺 45°，手机拍照/截图都带着它；
//   2. 防复制：题干区不可选中，copy/cut/右键被拦（作答框放行——复制自己的答案不算泄露）；
//   3. 防打印：打印预览只剩一张说明页，Ctrl+P/Ctrl+S 直接提示不支持。

const WM_CELLS = 18;
let wmSpans = null;
let wmTimer = null;

/// 水印文本（纯函数，单测/排查都用它）；时间是**本机**时钟，只用于追溯不看门禁。
function watermarkText(studentId, sessionId, date) {
  const p2 = (n) => String(n).padStart(2, '0');
  const t = `${p2(date.getHours())}:${p2(date.getMinutes())}:${p2(date.getSeconds())}`;
  return `学号 ${studentId} · 场次 #${sessionId} · ${t}`;
}

/// 水印密度分级：**按学号位数**分档（>8 位才放大空隙）。
///
/// 旧实现按整段文本长度 >26 分档，而「学号 2021001 · 场次 #1 · 23:10:55」就有 29 个
/// 字符——所有真实学号都会命中 `wm-long`，基础密度档等于不存在（v1.13.3 检视 P3-2）。
/// 纯函数便于单测；阈值 8 覆盖常见 5–8 位学号，9 位以上才需要更大空隙。
function watermarkDensityClass(studentId) {
  return String(studentId == null ? '' : studentId).length > 8 ? 'wm-long' : '';
}

function setupWatermark(studentId, sessionId) {
  const box = $('wm');
  if (!box || !studentId) return;
  box.classList.remove('hidden');
  if (!wmSpans || wmSpans.length !== WM_CELLS) {
    // 只建一次节点，之后每秒改 textContent：重建节点会让读屏/选中状态抖动。
    while (box.firstChild) box.removeChild(box.firstChild);
    wmSpans = [];
    for (let i = 0; i < WM_CELLS; i += 1) {
      const span = document.createElement('span');
      box.appendChild(span);
      wmSpans.push(span);
    }
  }
  const paint = () => {
    const text = watermarkText(studentId, sessionId || 0, new Date());
    box.classList.toggle('wm-long', watermarkDensityClass(studentId) === 'wm-long');
    for (const span of wmSpans) span.textContent = text;
    const printWm = $('printWm');
    if (printWm) printWm.textContent = text;
  };
  paint();
  if (!wmTimer) wmTimer = setInterval(paint, 1000);
}

/// 判断事件/选区是否落在「作答输入」里。作答框必须放行：学生要复制粘贴自己的代码/答案，
// 拦掉会直接破坏答题体验（而且那不是泄露题目）。
function isAnswerField(el) {
  if (!el || !el.closest) return false;
  return !!el.closest('input, textarea, .CodeMirror');
}

/// 是否落在「题目内容区」（`#questions`）。
///
/// v1.13.4 起防复制**只作用于题目区**（v1.13.3 检视 P3-1 / UX P2-5）：登录页地址、
/// 错误横幅、终态页、顶栏元数据都是排障/核对必须能复制的，旧实现把整页都拦了，
/// 提示语却写「禁止复制题目」——用户想复制 A 却被以 B 的理由拒绝。
function inQuestionArea(el) {
  if (!el || !el.closest) return false;
  return !!el.closest('#questions');
}

function selectionInQuestionArea() {
  try {
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0) return false;
    const node = sel.anchorNode;
    if (!node) return false;
    return inQuestionArea(node.nodeType === 1 ? node : node.parentElement);
  } catch (_) {
    return false;
  }
}

function selectionInAnswerField() {
  try {
    const sel = window.getSelection();
    if (!sel || sel.rangeCount === 0) return false;
    const node = sel.anchorNode;
    if (!node) return false;
    return isAnswerField(node.nodeType === 1 ? node : node.parentElement);
  } catch (_) {
    return false;
  }
}

function blockTextCopy(ev) {
  if (isAnswerField(ev.target) || selectionInAnswerField()) return;
  if (!inQuestionArea(ev.target) && !selectionInQuestionArea()) return;
  ev.preventDefault();
  toast('题目内容不可复制');
}

document.addEventListener('copy', blockTextCopy);
document.addEventListener('cut', blockTextCopy);
// 右键菜单是复制题目的另一条常见路径；只在题目区拦，且作答框/登录页/终态页保留。
document.addEventListener('contextmenu', (ev) => {
  if (isAnswerField(ev.target)) return;
  if (!inQuestionArea(ev.target) && !selectionInQuestionArea()) return;
  ev.preventDefault();
});

// Ctrl+P / Ctrl+S：浏览器快捷键无法被"禁止"，但可以在按下时给出明确提示，并让打印页无内容。
// 只在**作答中**（卷面已加载）拦：登录页/终态页按 Ctrl+S 或打印空白页不该被干扰。
document.addEventListener('keydown', (ev) => {
  const key = String(ev.key || '').toLowerCase();
  if (!paper || submitted) return;
  if ((ev.ctrlKey || ev.metaKey) && (key === 'p' || key === 's')) {
    ev.preventDefault();
    ev.stopPropagation();
    toast('考试期间不支持打印或保存页面');
  }
});
window.addEventListener('beforeprint', () => { if (paper && !submitted) toast('本页为在线答卷，不支持打印'); });

// ---------------------------------------------------------------- 切屏上报
// 只统计「离开页面」，不记录任何题目/答案内容；桌面端离线运行没有服务器可上报，
// 那边写本地审计日志（见客户端 focus-*.jsonl）。1 秒节流由服务端与这里各挡一次。
let lastEventSentAt = 0;
function showSwitchCount(n) {
  const el = $('switchCount');
  if (!el) return;
  // 客观陈述，不吓人：只在真的切过之后才显示。
  el.textContent = n > 0 ? `离开页面 ${n} 次` : '';
  // 术语对齐：网页顶栏叫「离开页面」，桌面端叫「切屏」，是同一个计数；悬停给出
  // 结论口径（只用于考务核对、不自动判罚），也便于学生/监考对上说法。
  el.title = '切屏次数（离开页面次数）：仅用于考务核对，不自动判罚。';
}
function reportPageEvent(kind) {
  if (!me || submitted) return;
  const now = Date.now();
  if (now - lastEventSentAt < 1000) return;
  lastEventSentAt = now;
  fetch('/api/monitor/event', {
    method: 'POST',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json', 'X-EES-CSRF': '1' },
    body: JSON.stringify({ kind }),
    // keepalive：切走/关页时最后一次上报也能发出去（体积极小）。
    keepalive: true,
  })
    .then((res) => (res.ok ? res.json() : null))
    .then((data) => {
      if (data && typeof data.switches === 'number') showSwitchCount(data.switches);
    })
    .catch(() => { /* 上报失败不影响作答；服务端有累计值，刷新后会对齐 */ });
}
document.addEventListener('visibilitychange', () => {
  reportPageEvent(document.visibilityState === 'hidden' ? 'hidden' : 'visible');
});
window.addEventListener('blur', () => reportPageEvent('blur'));
window.addEventListener('focus', () => reportPageEvent('focus'));

// 刷新/断线重连：带着会话 cookie 直接恢复，不必重新输学号。
async function boot() {
  try {
    apply(await api('/api/paper'));
  } catch (e) {
    if (e.status !== 401) {
      const why = netErrText(e);
      setNet(NETWORK_ERR_TEXT.has(why)
        ? '无法连接服务器（' + why + '）：请检查本机网络；若同学也打不开，请立即举手告诉监考。'
        : '无法连接服务器：' + why + '。请刷新页面重试。');
    }
  }
}
boot();

// 用表单提交而不是 click/keydown：原生的「回车登录」由浏览器负责，
// 也不会因为同时监听 click + keydown 而发两次登录请求。
$('loginForm').addEventListener('submit', (ev) => { ev.preventDefault(); login(); });

// 学生连不上时能报给监考的最有用信息：我打开的是哪个地址 + 浏览器错误码。
$('loginAddr').textContent = '本页地址：' + location.origin +
  '。若同学都能打开、只有你打不开，请把这行地址和浏览器错误码（ERR_…）告诉监考。';

// 服务端按 http/https 注入提示。明文告警的措辞**由服务端唯一决定**：v1.13.3 检视
// P3-7 发现前端曾把「仅限排障；请先和监考确认」改写成更弱的「本页未加密…可以继续
// 作答」，导致服务端测试断言的文案用户根本看不到。现在前端不再改写它。

$('submitRetryBtn').addEventListener('click', () => { showSubmitRetry(false); submit(false, true); });
// 关页/切后台时把还没发出去的作答冲掉（keepalive 能在页面卸载后继续发）。
// 不做本地存储：服务端才是权威副本，这里只补「最后 0–600 ms」的缺口。
function flushBeacon() {
  if (submitted || !dirty.size) return;
  // 不等在途的那批：页面卸载时微任务不保证执行，`finally` 基本跑不到；
  // 同一题重复 PUT 是幂等的，宁可多发一次也不要丢。
  for (const qid of [...dirty]) {
    const body = JSON.stringify({ qid, value: answers[qid] || '' });
    const opts = {
      method: 'PUT',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json', 'X-EES-CSRF': '1' },
      body,
    };
    // Fetch 规范：keepalive 请求体上限 64 KiB，超了会被直接拒绝；
    // 大会答案（代码题粘贴）退回普通请求，至少有机会在页面卸载前发出去。
    if (body.length <= 64 * 1024) opts.keepalive = true;
    fetch('/api/answer', opts)
      .then(res => {
        // fetch 对 4xx/5xx 也会 resolve：不判 ok 就会把「没存上」当成「存上了」，
        // 该题从 dirty 里被删掉、再也不会重发，封存的卡里就少了这一题。
        if (res.ok) { dirty.delete(qid); return; }
        if (res.status === 409) { submitted = true; lockAll(); showDone(me, terminationReason()); }
      })
      .catch(() => { /* 页面正在关闭，失败也没法再提示；dirty 保留，下次还能再试 */ });
  }
}
window.addEventListener('pagehide', flushBeacon);
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState === 'hidden') flushBeacon();
});

// 主动退出：先冲尾，再让服务端删 token 并清 cookie，最后回登录页。
let loggingOut = false;
async function logout() {
  if (loggingOut) return;
  if (!confirm('退出后需要重新输入学号；已保存的答案不会丢。')) return;
  loggingOut = true;
  const saved = await saveDirty();
  if (!saved) {
    setNet('还有作答没保存成功：请等网络恢复后再退出。');
    loggingOut = false;
    return;
  }
  try {
    await api('/api/logout', { method: 'POST', body: '{}' });
  } catch (e) {
    // 退出失败不能假装成功：此时 reload 会带着仍然有效的 cookie 自动回到原卷。
    setNet('网络不可用，未能退出：请关闭浏览器或稍后重试。');
    loggingOut = false;
    return;
  }
  paper = null;
  dirty.clear();
  location.reload();
}

$('reloginBtn').addEventListener('click', () => { paper = null; location.reload(); });

$('submitBtn').addEventListener('click', () => submit(false));
$('logoutBtn').addEventListener('click', logout);
window.addEventListener('beforeunload', e => { if (!submitted && paper) { e.preventDefault(); e.returnValue = ''; } });
if (!navigator.onLine) setNet('网络已断开：作答暂存在本页，恢复后会自动保存。请不要关闭页面。');
