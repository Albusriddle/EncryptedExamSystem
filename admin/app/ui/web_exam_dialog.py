"""网页考试：启动/停止本地 exam-server，并展示访问地址。"""

from __future__ import annotations

import codecs
import re
from datetime import datetime
from pathlib import Path

from PySide6.QtCore import QProcess, Qt, QTimer, QUrl
from PySide6.QtGui import QDesktopServices, QFontDatabase
from PySide6.QtWidgets import (
    QDialog,
    QFileDialog,
    QFormLayout,
    QFrame,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QMessageBox,
    QPlainTextEdit,
    QPushButton,
    QScrollArea,
    QVBoxLayout,
    QWidget,
)

from app.core.paths import executable_name
from app.core.webexam import (
    CERT_FILE_FILTER,
    DEFAULT_BIND,
    DEFAULT_HTTP_REDIRECT_PORT,
    DEFAULT_LOGIN_RATE_LIMIT,
    DEFAULT_PORT,
    DEFAULT_TIME_CHECK,
    KEY_FILE_FILTER,
    MAX_LOGIN_RATE_LIMIT,
    TIME_CHECK_MODES,
    TLS_CHECK_STRICT,
    TLS_CHECK_WARN,
    TLS_SOURCES,
    access_url,
    advertised_host,
    bind_choices,
    bind_warning,
    is_ready,
    port_available,
    validate_inputs,
    web_command,
)
from app.ui.widgets import NoWheelComboBox, NoWheelSpinBox, fit_button_text, make_checkbox

#: 就绪等待上限：默认档要等一次三源取时（无外网时约 6 秒），留足余量。
READY_TIMEOUT_MS = 30_000

#: 服务端横幅里的完整访问地址（v1.10.3 起这是**唯一权威**来源）。
_RE_READY_URL = re.compile(r"考试服务已启动：(https?://[^\s]+)")
#: 监考页地址（含令牌，老师需要复制/打开）。
_RE_MONITOR_URL = re.compile(r"监考页：(http\S+)")
#: 地址里的令牌参数：`?t=<token>`（也可能在 `&` 之后）。
_RE_MONITOR_TOKEN = re.compile(r"(?P<prefix>[?&]t=)(?P<token>[^&\s]+)")


def mask_monitor_token(url: str) -> str:
    """把监考地址里的令牌替换成圆点（用于界面显示；复制仍给完整地址）。"""
    return _RE_MONITOR_TOKEN.sub(lambda m: m.group("prefix") + "••••", url)


#: 这些主机名的地址学生必然访问不到，界面必须红字拦截。
_LOOPBACK_HOSTS = ("127.0.0.1", "localhost", "::1")

_TIME_CHECK_LABELS = {
    "off": "off：不校验（完全依赖本机时钟）",
    "warn": "warn：只告警（默认，机房无外网也能开考）",
    "require": "require：不通过就拒绝启动",
}


class WebExamDialog(QDialog):
    """非模态对话框：考试期间可一直开着，关闭时自动停服务。"""

    def __init__(
        self,
        parent,
        package: str,
        keyfile: str,
        roster: list[int] | None = None,
        roster_provider=None,
    ) -> None:
        super().__init__(parent)
        self.setWindowTitle("网页考试（局域网）")
        # 监考页要显示「名单里谁还没登录」，而服务端从包里读不到名单，这里先记下学号，
        # 启动前写成 `<答题卡目录>/roster.txt` 再传给 `--roster`。
        # 名单来自 ProjectState，理论上已校验；这里再挡一次非 int/超范围值：
        # `int(i)` 对脏数据（字符串/超大整数）会抛异常或写出非法 roster（P3-16）。
        from app.core.models import U64_MAX

        raw_roster = roster or []
        self._roster_ids = sorted(
            {
                int(i)
                for i in raw_roster
                if isinstance(i, int) and not isinstance(i, bool) and 0 < int(i) <= U64_MAX
            }
        )
        # 对话框是**非模态、可长期开着**的：老师完全可能先打开它、再去 [学生] 页加人，
        # 然后才点启动。所以在 `start_server()` 时重新取一次名单（有 provider 时），
        # 否则监考页的「谁还没进来」用的是打开对话框那一刻的快照。
        self._roster_provider = roster_provider
        # 名单文件的路径：由 `_write_roster()` 在**启动时**填好，`_command_args()` 只读。
        # 分这两步是因为 `_command_args()` 会被测试/预览反复调用，而写盘属于副作用。
        self._roster_path: Path | None = None
        self._start_count = 0
        #: 进程是否真的被拉起过。测试会直接喂横幅伪造就绪状态而不启动进程；用这个标志
        #: 避免「关闭对话框」在测试里弹出无人可点的模态确认框（会把 pytest 挂死）。
        self._process_started = False
        self.proc = QProcess(self)
        self.proc.setProcessChannelMode(QProcess.ProcessChannelMode.MergedChannels)
        self.proc.readyReadStandardOutput.connect(self._read_output)
        self.proc.finished.connect(self._on_finished)
        self.proc.started.connect(self._on_started)
        self.proc.errorOccurred.connect(self._on_error)

        # 就绪状态：只有看到服务端打印「考试服务已启动」才显示访问地址。
        self._output_buffer = ""
        self._ready = False
        # 服务端横幅里的**完整**访问地址与监考页地址（v1.10.3 起以横幅为唯一权威）。
        # 为什么不再自己拼 host：GUI 与服务端各自探测时，网络在启动瞬间变化（或两套实现
        # 漂移）会让「日志里的横幅」与「界面上的地址」不一致；以横幅为准就不会。
        self._banner_url: str | None = None
        self._monitor_url: str | None = None
        # 服务端横幅里的真实 scheme（`https` / `http`）。
        #
        # 为什么地址不能看勾选框：勾选框只决定「下一次启动」的 argv；运行中改它不会
        # 影响已经在跑的进程。v1.5.1 复审就抓到这个误导——运行中取消勾选，界面地址
        # 立刻变成 http://，而进程仍在同一端口跑 TLS，老师照此通知学生，全班连不上。
        self._banner_scheme: str | None = None
        # 跨数据块累积解码：`readyReadStandardOutput` 不保证按字符边界切分，按块
        # `decode(..., "replace")` 会把一个汉字的 3 个字节切坏，就绪标志正好被切中时
        # 界面会永远停在「正在启动」直到超时。
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._ready_timer = QTimer(self)
        self._ready_timer.setSingleShot(True)
        self._ready_timer.timeout.connect(self._on_ready_timeout)

        form = QFormLayout()
        self.edit_package = QLineEdit(package)
        self.edit_keyfile = QLineEdit(keyfile)
        self.spin_port = NoWheelSpinBox()
        self.spin_port.setRange(1024, 65535)
        self.spin_port.setValue(DEFAULT_PORT)

        # v1.5.0 起服务端默认 HTTPS（自签证书）。关闭它是**危险方向**：明文 HTTP 下
        # 同网段任何人都能抓到学生作答、PIN 与会话 cookie，所以取消勾选要二次确认。
        self.chk_tls = make_checkbox("使用 HTTPS（自签证书，推荐）")
        self.chk_tls.setChecked(True)
        self.chk_tls.setToolTip(
            "默认开启：服务端自动生成自签证书，学生首次打开会提示「不安全」，"
            "点「高级 → 继续前往」即可。\n"
            "iPad / iPhone 上的 Chrome 无法绕过证书警告，请改用 Safari。\n"
            "教师屏会显示证书指纹，学生可在浏览器证书详情里核对（防中间人）。\n"
            "关闭后走明文 HTTP——同网段可嗅探答案，仅建议排障时使用。"
        )
        self.chk_tls.clicked.connect(self._on_tls_clicked)
        self.edit_answers = QLineEdit(str(Path(package).parent / "web-answers") if package else "")

        # ---- 证书来源（v1.7.0）：自签 / 学校自己的证书 ----
        #
        # 为什么要给这个开关：有内网 CA 的学校希望自己的证书，而不是「每次点继续」的自签；
        # 但界面此前只有「使用 HTTPS」一个勾选框，老师只能改命令行启动。
        self.combo_tls_source = NoWheelComboBox()
        self.combo_tls_source.addItem("自签（服务端自动生成）", "auto")
        self.combo_tls_source.addItem("自己的证书（内网 CA）", "custom")
        self.combo_tls_source.setToolTip(
            "自签（默认）：服务端首次启动自动生成证书，学生点「高级 → 继续前往」。\n"
            "自己的证书：用学校内网 CA 签发的证书，需要选证书文件与私钥文件。\n"
            "服务端启动时会自检（私钥配套 / EKU / 链 / 有效期 / SAN），"
            "致命问题会拒绝启动并在日志里打印原因。"
        )
        self.combo_tls_source.currentIndexChanged.connect(lambda _i: self._sync_cert_state())

        # 三行文件选择 + 严格自检，整体放进一个容器：选「自签」时整块隐藏，
        # 表单不会留下三个空行。
        self.cert_box = QWidget()
        cert_form = QFormLayout(self.cert_box)
        cert_form.setContentsMargins(0, 0, 0, 0)

        self.edit_cert = QLineEdit()
        self.edit_key = QLineEdit()
        self.edit_ca = QLineEdit()
        self.btn_pick_cert = QPushButton("浏览…")
        self.btn_pick_key = QPushButton("浏览…")
        self.btn_pick_ca = QPushButton("浏览…")
        for btn in (self.btn_pick_cert, self.btn_pick_key, self.btn_pick_ca):
            fit_button_text(btn)
        cert_form.addRow("证书文件", self._file_row(self.edit_cert, self.btn_pick_cert))
        cert_form.addRow("私钥文件", self._file_row(self.edit_key, self.btn_pick_key))
        cert_form.addRow("CA 证书（可选）", self._file_row(self.edit_ca, self.btn_pick_ca))

        # 严格自检：默认关（= 服务端 `--tls-check warn`）。开着意味着「过期 / SAN 缺地址
        # 也拒绝启动」——只有真正严格的内网才该开，否则考场会因为证书快到期而开不了考。
        self.chk_tls_strict = make_checkbox("严格自检（过期 / SAN 不完整也拒绝启动）")
        self.chk_tls_strict.setToolTip(
            "对应服务端 --tls-check strict。\n"
            "关闭（默认）：私钥不配套 / 缺 serverAuth / 链不可信 → 拒绝启动；"
            "证书过期或 SAN 缺地址只告警，学生仍可点「继续」。\n"
            "开启：上述告警也拒绝启动。"
        )
        cert_form.addRow("", self.chk_tls_strict)

        self.btn_pick_cert.clicked.connect(
            lambda: self._pick_file(self.edit_cert, "选择证书文件", CERT_FILE_FILTER)
        )
        self.btn_pick_key.clicked.connect(
            lambda: self._pick_file(self.edit_key, "选择私钥文件", KEY_FILE_FILTER)
        )
        self.btn_pick_ca.clicked.connect(
            lambda: self._pick_file(self.edit_ca, "选择 CA 证书（可选）", CERT_FILE_FILTER)
        )

        # 监听地址：默认所有网卡；多网卡教师机只绑 LAN 地址时，外网侧根本连不上。
        # 下拉里现在会列出**每一个**非回环 IPv4（v1.10.3），不再只给「默认路由那块网卡」。
        self.combo_bind = NoWheelComboBox()
        self.btn_redetect = QPushButton("重新检测")
        fit_button_text(self.btn_redetect)
        self.btn_redetect.setToolTip(
            "重新探测本机局域网地址（插拔网线 / 切换 Wi-Fi 后点这里）。\n"
            "探测不到时请用 ipconfig 查本机 IPv4，填到「学生访问地址」里。"
        )
        self.btn_redetect.clicked.connect(self._rebuild_bind_choices)
        self.lbl_bind_warning = QLabel("")
        self.lbl_bind_warning.setWordWrap(True)
        self.lbl_bind_warning.setStyleSheet("color:#b03030;")
        self.lbl_bind_warning.setVisible(False)
        self._rebuild_bind_choices()
        self.combo_bind.currentIndexChanged.connect(lambda _i: self._refresh_url())

        # 学生访问地址（v1.10.3）：服务端探测不到局域网地址时，这是老师唯一的自救入口，
        # 也是「横幅地址 / 证书 SAN / 界面显示」三者的统一来源（下发 `--advertise-host`）。
        self.edit_advertise = QLineEdit()
        self.edit_advertise.setPlaceholderText("留空=自动检测；学生打不开时可手填本机局域网 IP")
        self.edit_advertise.setToolTip(
            "会作为服务端 --advertise-host 下发：启动横幅的地址、证书 SAN 都用它。\n"
            "什么时候要填：界面地址是 127.0.0.1（说明自动探测不到局域网地址，"
            "常见于没有默认网关的隔离机房），而教师机 ipconfig 里明明有 192.168.x.x。\n"
            "示例：192.168.1.5 / exam.school.local；IPv6 可写 [fe80::1]。"
        )
        self.edit_advertise.textChanged.connect(lambda _t: self._refresh_url())

        # 时间校验档位：默认 warn。选 require 意味着「取时失败就不让开考」，
        # 在隔离局域网里会直接停考，所以文案里把后果写清楚。
        self.combo_time_check = NoWheelComboBox()
        for mode in TIME_CHECK_MODES:
            self.combo_time_check.addItem(_TIME_CHECK_LABELS[mode], mode)
        self.combo_time_check.setCurrentIndex(TIME_CHECK_MODES.index(DEFAULT_TIME_CHECK))
        self.combo_time_check.setToolTip(
            "启动时用三个公共站点核对网络时间。\n"
            "warn（默认）：取时失败只写日志，照常开考；\n"
            "require：取时失败或本机时钟偏差过大就不启动（适合有外网的考场）；\n"
            "off：完全不校验（不推荐，场次判定将完全依赖本机时钟）。"
        )

        # 同 IP 登录上限：0 = 不限。
        self.spin_rate_limit = NoWheelSpinBox()
        self.spin_rate_limit.setRange(0, MAX_LOGIN_RATE_LIMIT)
        self.spin_rate_limit.setValue(DEFAULT_LOGIN_RATE_LIMIT)
        self.spin_rate_limit.setSuffix(" 次/分钟（0 = 不限）")
        self.spin_rate_limit.setToolTip(
            "同一 IP 每分钟允许的登录尝试次数，默认 60。\n"
            "学生各自一个 IP 时通常用不到；若整班在同一个 NAT 后面、或做并发演练，"
            "把它调大或设成 0。"
        )

        form.addRow("考试包", self.edit_package)
        form.addRow("K_manifest", self.edit_keyfile)
        form.addRow("端口", self.spin_port)
        form.addRow("HTTPS", self.chk_tls)
        form.addRow("证书来源", self.combo_tls_source)
        form.addRow(self.cert_box)
        bind_row = QWidget()
        bind_lay = QHBoxLayout(bind_row)
        bind_lay.setContentsMargins(0, 0, 0, 0)
        bind_lay.addWidget(self.combo_bind, 1)
        bind_lay.addWidget(self.btn_redetect)
        form.addRow("监听地址", bind_row)
        form.addRow(self.lbl_bind_warning)
        form.addRow("学生访问地址", self.edit_advertise)
        form.addRow("时间校验", self.combo_time_check)
        form.addRow("同 IP 登录上限", self.spin_rate_limit)
        form.addRow("答题卡目录", self.edit_answers)
        # 让老师知道证书落在哪、以及为什么学生会看到一次警告页——否则第一节课
        # 会被「浏览器说不安全」的举手打断。
        form.addRow(
            "证书",
            QLabel(
                "自签：由服务端自动生成到「答题卡目录/tls/」下（首次访问点「高级 → 继续前往」）"
            ),
        )

        self.lbl_url = QLabel("未启动")
        # 地址要能选中复制（老师经常要把地址贴到班级群）。
        self.lbl_url.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        # 回环 / 探测失败时的红字：地址本身照常显示，但必须一眼看出「学生打不开」。
        self.lbl_url_warn = QLabel("")
        self.lbl_url_warn.setWordWrap(True)
        self.lbl_url_warn.setStyleSheet("color:#b03030;")
        self.lbl_url_warn.setVisible(False)
        # 运行中所有「会影响进程行为」的输入都被禁用；这行文字说明原因。
        self.lbl_locked = QLabel("")
        self.lbl_locked.setStyleSheet("color:#b03030;")
        self.btn_start = QPushButton("启动服务")
        self.btn_stop = QPushButton("停止")
        self.btn_stop.setEnabled(False)
        self.btn_copy = QPushButton("复制地址")
        self.btn_clear_log = QPushButton("清空日志")
        for btn in (self.btn_start, self.btn_stop, self.btn_copy, self.btn_clear_log):
            fit_button_text(btn)
        self.btn_start.clicked.connect(self.start_server)
        self.btn_stop.clicked.connect(self._on_stop_clicked)
        self.btn_copy.clicked.connect(self._copy_url)
        self.btn_clear_log.clicked.connect(self.log_clear)
        row = QHBoxLayout()
        row.addWidget(self.btn_start)
        row.addWidget(self.btn_stop)
        row.addWidget(self.btn_copy)
        row.addWidget(self.btn_clear_log)
        row.addStretch(1)

        # 监考页（v1.10.3 起从启动横幅解析，含令牌）：老师需要打开/复制它，之前只在日志里。
        self.lbl_monitor = QLabel("监考页：未启动")
        self.lbl_monitor.setTextInteractionFlags(Qt.TextInteractionFlag.TextSelectableByMouse)
        self.lbl_monitor.setWordWrap(True)
        # 令牌默认遮罩：教师机常接投影/共享屏幕，完整令牌一旦被看到，
        # 任何人都能替学生收卷/终止（UX P3-15）。需要看完整令牌时勾「显示令牌」。
        self.btn_show_token = QPushButton("显示令牌")
        self.btn_show_token.setCheckable(True)
        self.btn_show_token.setToolTip("在界面上显示完整监考令牌（投影/共享屏幕时请勿打开）")
        self.btn_show_token.toggled.connect(lambda _on: self._show_monitor_url())
        self.btn_open_monitor = QPushButton("打开监考页")
        self.btn_copy_monitor = QPushButton("复制监考地址")
        for btn in (self.btn_open_monitor, self.btn_copy_monitor, self.btn_show_token):
            fit_button_text(btn)
            btn.setEnabled(False)
        self.btn_open_monitor.clicked.connect(self._open_monitor_page)
        self.btn_copy_monitor.clicked.connect(self._copy_monitor_url)
        monitor_row = QHBoxLayout()
        monitor_row.addWidget(self.btn_open_monitor)
        monitor_row.addWidget(self.btn_copy_monitor)
        monitor_row.addWidget(self.btn_show_token)
        monitor_row.addStretch(1)

        self.log = QPlainTextEdit()
        self.log.setReadOnly(True)
        # 服务端日志里有 SHA-256 指纹、端口、路径；等宽字体才核对得动。
        self.log.setFont(QFontDatabase.systemFont(QFontDatabase.SystemFont.FixedFont))
        # 日志区给一个最小高度：v1.7.0 多了「证书来源」+ 三行文件选择后，只靠布局
        # 分配会让它缩到 70 px（Windows 上实测），而老师排查启动失败全靠这块内容。
        # 用最小高度（不是固定高度）→ 窗口最小尺寸会跟着长，窗口够高时日志仍可伸展。
        self.log.setMinimumHeight(120)
        self.log.setPlaceholderText("服务输出…")

        # 表单放进滚动区：1366×768@125% 的笔记本上可用高度只有约 614 px，而表单
        # （证书三行 + 地址 + 提示）本来就高；没有滚动区时窗口高于屏幕，底部日志不可达。
        form_host = QWidget()
        form_host.setLayout(form)
        self.form_scroll = QScrollArea()
        self.form_scroll.setWidgetResizable(True)
        self.form_scroll.setFrameShape(QFrame.Shape.NoFrame)
        self.form_scroll.setWidget(form_host)

        lay = QVBoxLayout(self)
        lay.addWidget(self.form_scroll)
        lay.addWidget(QLabel("学生访问地址（服务就绪后显示）："))
        lay.addWidget(self.lbl_url)
        lay.addWidget(self.lbl_url_warn)
        lay.addWidget(self.lbl_locked)
        lay.addLayout(row)
        lay.addWidget(self.lbl_monitor)
        lay.addLayout(monitor_row)
        lay.addWidget(self.log, 1)
        lay.addWidget(
            QLabel(
                "默认 HTTPS（自签证书）：学生首次访问点「高级 → 继续前往」；iPad/iPhone 用 Safari；"
                "关闭 HTTPS 为明文（同网段可嗅探），仅建议排障时使用。"
                "「自己的证书」需要服务端启动时通过自检（私钥配套 / EKU / 链 / 有效期 / SAN），"
                "失败会拒绝启动并在下方日志里打印原因。"
            )
        )

        # 先按默认（自签）把证书区域收起来；此后由 `_sync_cert_state()` 统一维护。
        self._inputs_editable = True
        # 先给一个兜底下界（第一轮 `_sync_cert_state()` 会用到它），量完真实值后覆盖。
        self._min_height = 640
        self._sync_cert_state()
        # 高度按**内容**自适应，不用固定像素：v1.7.0 多了「证书来源」+ 三行文件选择，
        # 而固定像素在 150% DPI 的机器上会被折算成更小的逻辑高度，把日志区挤没
        # （老师排查启动失败全靠那块日志）。这里先量一次「证书区域也可见」时的高度。
        self.cert_box.show()
        # 量两样东西：`sizeHint`（舒适高度）与「布局最小需要」（窗口不能再矮于它）。
        # 都必须在「证书区可见」时量——否则切到「自己的证书」后窗口会被内容裁掉。
        hint = self.sizeHint().height()
        self._min_height = max(640, self.minimumSizeHint().height())
        self._sync_cert_state()  # 自签时把它收回去
        self.setMinimumSize(720, self._min_height)
        self.resize(720, max(640, hint))

    # -- 地址 / 监听 -------------------------------------------------------

    def _advertise_override(self) -> str | None:
        """老师在「学生访问地址」里手填的值（空 = 让服务端自动探测）。"""
        text = self.edit_advertise.text().strip()
        return text or None

    def _rebuild_bind_choices(self) -> None:
        """重建「监听地址」候选；尽量保留老师当前选中的值。

        v1.10.3：不再只给「默认路由那块网卡」，而是每一个非回环 IPv4 都列出来
        （本机复核实测有 8 个 IPv4，旧实现只显示 1 个，地址错时无法自救）。
        """
        current = None
        if self.combo_bind.count():
            current = str(self.combo_bind.currentData() or "")
        self.combo_bind.blockSignals(True)
        self.combo_bind.clear()
        choices = bind_choices()
        for value, label in choices:
            self.combo_bind.addItem(label, value)
        values = [value for value, _label in choices]
        if current in values:
            self.combo_bind.setCurrentIndex(values.index(current))
        self.combo_bind.blockSignals(False)
        warning = bind_warning()
        self.lbl_bind_warning.setText(warning or "")
        self.lbl_bind_warning.setVisible(bool(warning))
        self.combo_bind.setToolTip(
            "服务端监听哪块网卡。默认「全部网卡」（0.0.0.0）。\n"
            "教师机同时连着校园网 / VPN / 虚拟网卡时，选「仅 <机房网卡地址>」可以让学生"
            "只在机房侧访问；「仅本机」只给自己在本机打开浏览器调试用（学生连不上）。\n"
            "下拉里每一项都是本机真实存在的 IPv4；探测不到时点「重新检测」。"
        )

    def _bind(self) -> str:
        value = str(self.combo_bind.currentData() or DEFAULT_BIND)
        return value

    def _url_is_loopback(self) -> bool:
        """当前显示的地址是不是「学生必然访问不到」的本机地址。"""
        match = re.match(r"https?://(\[[^\]]+\]|[^:/]+)", self.lbl_url.text())
        if not match:
            return False
        host = match.group(1).strip("[]").lower()
        return host in _LOOPBACK_HOSTS

    def _refresh_url_warning(self) -> None:
        """按当前地址更新红字与「复制」按钮状态。"""
        text = self.lbl_url.text()
        if "未能自动探测" in text:
            warning = (
                "未能自动探测局域网地址：请在「学生访问地址」里手填本机局域网 IP"
                "（用 ipconfig / ip -4 addr 查），再启动服务。"
            )
        elif self._url_is_loopback():
            warning = (
                "⚠ 这是本机地址，学生无法访问：只有教师机自己打得开。"
                "请把「监听地址」改成「全部网卡」，或手填本机局域网 IP。"
            )
        else:
            warning = ""
        self.lbl_url_warn.setText(warning)
        self.lbl_url_warn.setVisible(bool(warning))
        self.btn_copy.setEnabled(bool(re.match(r"https?://", text)))

    def _log_gui(self, message: str) -> None:
        """GUI 自己的提示统一加 `[管理端]` 前缀：与 server 输出混排时能分清来源。"""
        self.log.appendPlainText(f"[管理端] {message}")

    def log_clear(self) -> None:
        self.log.clear()

    # -- 证书区域 ---------------------------------------------------------

    @staticmethod
    def _file_row(edit: QLineEdit, button: QPushButton) -> QWidget:
        """一行「路径输入 + 浏览按钮」：两个控件装进容器，方便整行启停。"""
        box = QWidget()
        row = QHBoxLayout(box)
        row.setContentsMargins(0, 0, 0, 0)
        row.addWidget(edit, 1)
        row.addWidget(button)
        return box

    def _pick_file(self, edit: QLineEdit, title: str, name_filter: str) -> None:
        start = edit.text().strip() or str(Path.home())
        path, _selected = QFileDialog.getOpenFileName(self, title, start, name_filter)
        if path:
            edit.setText(path)

    def _tls_source(self) -> str:
        value = str(self.combo_tls_source.currentData() or TLS_SOURCES[0])
        return value if value in TLS_SOURCES else TLS_SOURCES[0]

    def _https_enabled(self) -> bool:
        return self.chk_tls.isChecked()

    def _clear_cert_fields(self) -> None:
        """切回自签时清空三个路径与严格勾选。

        为什么必须清空：`_command_args()` 虽然有 `_tls_args()` 兜底，但只要哪天有人
        绕过它直接拼参数，残留路径就会让服务端拿自签的 `--tls auto` 配外部证书启动——
        那种「界面显示自签、实际用了外部证书」的错配最难查。清空是第二道闸。
        """
        for edit in (self.edit_cert, self.edit_key, self.edit_ca):
            edit.clear()
        self.chk_tls_strict.setChecked(False)

    def _sync_cert_state(self) -> None:
        """按「HTTPS 开关 / 证书来源 / 是否运行中」统一维护证书区域。"""
        https_on = self._https_enabled()
        custom = self._tls_source() == "custom" and https_on
        self.cert_box.setVisible(custom)
        if not custom:
            self._clear_cert_fields()
        # 明文模式下「证书来源」毫无意义：禁用，免得老师切过去以为生效了。
        self.combo_tls_source.setEnabled(self._inputs_editable and https_on)
        self.cert_box.setEnabled(self._inputs_editable and https_on)
        # 下界在构造时就用「证书区可见」的状态钉好了（`self._min_height`）。这里不能按
        # 「当前」minimumSizeHint 去改它：切换来源时布局还没激活，量到的是旧值，
        # 会把下界改小、窗口反而被裁（Windows 上实测 642 < 696）。
        # 宁可窗口高一点，也不让日志区被压扁——这是 Windows CI 两次红的取舍
        # （老师排查「服务端起不来」全靠那块日志，而窗口高度多 50 px 没人会抱怨）。
        if self.height() < self._min_height:
            self.resize(max(self.width(), 720), self._min_height)

    def _tls_args(self) -> dict[str, object]:
        """把界面上的证书选择映射成 `web_command()` / `validate_inputs()` 的四个参数。

        `auto`（自签）或「没勾 HTTPS」时四个值全是 None —— argv 里一个证书参数都不出现，
        与 v1.6.x 的行为完全一致。
        """
        empty: dict[str, object] = {
            "tls_cert": None,
            "tls_key": None,
            "tls_ca": None,
            "tls_check": None,
        }
        if self._tls_source() != "custom" or not self._https_enabled():
            return empty
        args: dict[str, object] = {}
        for key, edit in (
            ("tls_cert", self.edit_cert),
            ("tls_key", self.edit_key),
            ("tls_ca", self.edit_ca),
        ):
            text = edit.text().strip()
            args[key] = Path(text) if text else None
        # 用具名常量而不是字面量：档位改名时这里跟着变，core 的校验也能兜住。
        args["tls_check"] = TLS_CHECK_STRICT if self.chk_tls_strict.isChecked() else TLS_CHECK_WARN
        return args

    # -- 参数 -------------------------------------------------------------

    def _time_check(self) -> str:
        return str(self.combo_time_check.currentData())

    def _confirm_time_check_off(self) -> bool:
        """`off` 档要二次确认；其它档位直接放行。

        抽成方法是为了能单独测「危险方向必须确认」这条规则，
        不必真的把服务拉起来。
        """
        if self._time_check() != "off":
            return True
        answer = QMessageBox.question(
            self,
            "确认关闭时间校验？",
            "关闭后场次判定将完全依赖教师机系统时钟：时钟设错就会判错开考 / 收卷，"
            "而且启动日志里不会再有网络时间提示。\n\n确定用 off 档启动吗？",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        return answer == QMessageBox.StandardButton.Yes

    def _login_rate_limit(self) -> int:
        return int(self.spin_rate_limit.value())

    def _answers_dir(self) -> Path:
        """答题卡目录：留空时回退到 `<考试包目录>/web-answers`。

        为什么不能直接把空串传给服务端：`--answers-dir ""` 会被 clap 当成「缺参数」
        直接退出（退出码 2），老师看到的是「启动超时」，而界面明明预填过值——
        清空一次就再也起不来。界面预填值、建目录、传参必须用**同一个**回退逻辑。
        """
        raw = self.edit_answers.text().strip()
        if raw:
            return Path(raw)
        package = Path(self.edit_package.text().strip())
        return package.parent / "web-answers"

    def _set_inputs_enabled(self, enabled: bool) -> None:
        """服务运行期间禁用会改变进程行为的输入。

        为什么：这些值只在点「启动」那一刻被读进 argv；运行中改了不会生效，但老师
        会以为立刻生效（v1.5.1 复审就抓到「运行中切 HTTPS：界面地址变了、进程还在
        跑 TLS」）。真要改就「停止 → 再启动」，界面用一行红字说明。
        """
        for widget in (
            self.edit_package,
            self.edit_keyfile,
            self.spin_port,
            self.chk_tls,
            self.combo_tls_source,
            self.combo_bind,
            self.btn_redetect,
            self.combo_time_check,
            self.spin_rate_limit,
            self.edit_answers,
            self.edit_advertise,
        ):
            widget.setEnabled(enabled)
        self._inputs_editable = enabled
        # 证书区域还受「HTTPS 是否开启」影响，交给同一个入口维护，避免两处各写一半。
        self._sync_cert_state()
        self.lbl_locked.setText("" if enabled else "改动需重启服务生效")

    def _write_roster(self) -> Path | None:
        """把项目学号写成 `--roster` 要的格式（每行一个学号，# 开头为注释）。

        为什么由管理端写：服务端从考试包里读不到「谁在这个班」——session header 是匿名的
        （只有 tag + 密文），运行时只能数出信封个数。没有名单，监考页就显示不了
        「谁还没进来」，而那正是监考最关心的一件事。

        Returns:
            写好的文件路径；没有学号、或目录不可写（只读盘 / 权限）时返回 None——
            后者只在日志里告警，**不阻断启动**（服务本身还能用，只是监考页只显示已登录的人）。
        """
        ids = sorted({int(i) for i in self._roster_ids})
        if not ids:
            self._roster_path = None
            return None
        path = self._answers_dir() / "roster.txt"
        lines = ["# 监考名单（每行一个学号；由管理端在启动时生成）"]
        lines += [str(i) for i in ids]
        try:
            path.parent.mkdir(parents=True, exist_ok=True)
            from app.core.fsutil import atomic_write

            atomic_write(path, ("\n".join(lines) + "\n").encode("utf-8"))
        except Exception as exc:  # noqa: BLE001 - 名单写不进去不能拦住启动
            # 名单写不进去（只读盘 / 权限 / 路径是文件）不能拦住启动：服务本身还能用，
            # 只是监考页看不到「谁还没进来」。静默失败会更糟——老师会以为名单生效了。
            #
            # 为什么连 ImportError 一起兜：v1.13.4 曾把文件写入绑到强依赖
            # `cryptography` 的 app.core.secure，打包漏带该模块时 ImportError 会从
            # `start_server` 槽里抛出，网页考试服务直接起不来（与"名单失败不影响启动"
            # 的设计相反）。现在写盘已挪到零第三方依赖的 app.core.fsutil，但仍保留
            # 兜底，避免以后再把通用写盘绑回加密模块。
            self._log_gui(
                f"⚠ 监考名单写入失败：{path}（{type(exc).__name__}: {exc}）"
                "→ 监考页只显示已登录的学生"
            )
            self._roster_path = None
            return None
        self._roster_path = path
        return path

    def _command_args(self) -> list[str]:
        """按当前界面值拼出 argv（不含程序路径以外的改动，便于测试）。

        抽成方法是为了让测试能直接断言「界面 → 命令行」的映射，
        不必真的把服务拉起来。
        """
        return web_command(
            server=self._server_path(),
            roster=self._roster_path,
            package=Path(self.edit_package.text().strip()),
            keyfile=Path(self.edit_keyfile.text().strip()),
            port=self.spin_port.value(),
            answers_dir=self._answers_dir(),
            bind=self._bind(),
            advertise_host=self._advertise_override(),
            time_check=self._time_check(),
            login_rate_limit=self._login_rate_limit(),
            # TLS 模式必须显式下发：老版 exam-server 不认这个参数会立刻报错，
            # 而不是「界面显示 https、实际跑 http」这种没人能发现的静默错配。
            tls="auto" if self.chk_tls.isChecked() else "off",
            # 自己的证书（custom）才带这四个；自签时全是 None，argv 与 v1.6.x 一致。
            **self._tls_args(),  # type: ignore[arg-type]
        )

    def _server_path(self) -> Path:
        import sys

        name = executable_name("exam-server")
        cands = []
        if getattr(sys, "_MEIPASS", None):
            cands.append(Path(sys._MEIPASS) / name)
        if getattr(sys, "frozen", False):
            cands.append(Path(sys.executable).parent / name)
        root = Path(__file__).resolve().parents[3]
        cands += [
            root / "target" / "release" / name,
            root / "target" / "debug" / name,
        ]
        cands += [d / name for d in sorted((root / "target").glob("*/release"))]
        for c in cands:
            if c.is_file():
                return c
        return cands[0]

    # -- 生命周期 ---------------------------------------------------------

    def _refresh_roster_from_provider(self) -> None:
        """启动前重新取一次项目学号（对话框可能开了很久，老师期间加过人）。"""
        if self._roster_provider is None:
            return
        try:
            self._roster_ids = sorted({int(i) for i in self._roster_provider()})
        except (TypeError, ValueError):
            self._log_gui("⚠ 读取监考名单失败：名单文件将沿用打开对话框时的快照")

    def _confirm_bind_loopback(self) -> bool:
        """监听地址选「仅本机」是危险方向：学生必然连不上，必须二次确认。

        确认挂在用户动作（点「启动」）上，符合 AGENTS §7.6。
        """
        if self._bind() != "127.0.0.1":
            return True
        answer = QMessageBox.question(
            self,
            "确认只监听本机？",
            "「仅本机（127.0.0.1）」只有教师机自己打得开，**学生设备无法连接**。\n\n"
            "只在教师机本机调试时使用。要给学生用，请把「监听地址」改成「全部网卡」。\n\n"
            "确定用「仅本机」启动吗？",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        return answer == QMessageBox.StandardButton.Yes

    def start_server(self) -> None:
        package = Path(self.edit_package.text().strip())
        keyfile = Path(self.edit_keyfile.text().strip())
        err = validate_inputs(
            package,
            keyfile,
            self.spin_port.value(),
            bind=self._bind(),
            time_check=self._time_check(),
            login_rate_limit=self._login_rate_limit(),
            tls="auto" if self.chk_tls.isChecked() else "off",
            advertise_host=self._advertise_override(),
            **self._tls_args(),  # type: ignore[arg-type]
        )
        if err:
            QMessageBox.warning(self, "无法启动", err)
            return
        if not port_available(self.spin_port.value(), self._bind()):
            QMessageBox.warning(
                self,
                "端口被占用",
                f"端口 {self.spin_port.value()} 在「{self._bind()}」上无法绑定。\n"
                "换一个端口，或在命令行用 netstat -ano | findstr :"
                f"{self.spin_port.value()} 找到占用它的程序后关闭。",
            )
            return
        # 旧书签（http://IP:8080/）靠服务端另起的明文端口做 301 跳转。它被占用时**不拦启动**
        # （主服务照常可用），但必须写进日志：否则老师会以为旧链接还能用，学生打开却是报错。
        if (
            self.chk_tls.isChecked()
            and self.spin_port.value() != DEFAULT_HTTP_REDIRECT_PORT
            and not port_available(DEFAULT_HTTP_REDIRECT_PORT, self._bind())
        ):
            self._log_gui(
                "⚠ 明文跳转端口 "
                f"{DEFAULT_HTTP_REDIRECT_PORT} 被占用：旧书签 "
                f"http://…:{DEFAULT_HTTP_REDIRECT_PORT}/ 不会自动跳到 HTTPS，"
                "请把新地址（https）发给学生。"
            )
        # 关掉时间校验是「危险方向」：场次判定会完全依赖教师机时钟，而且不再有任何提示。
        # 按项目约定，危险方向的切换要二次确认，且确认挂在用户动作（这里是点「启动」）上。
        if not self._confirm_time_check_off():
            return
        if not self._confirm_bind_loopback():
            return
        server = self._server_path()
        if not server.is_file():
            QMessageBox.warning(self, "找不到服务端", f"缺少 exam-server：{server}")
            return
        # 建目录与 `--answers-dir` 必须用同一个回退值，否则「留空」时目录建了、
        # 服务端却因为空参数起不来（见 `_answers_dir`）。
        answers = self._answers_dir()
        answers.mkdir(parents=True, exist_ok=True)
        # 名单文件在这里写（而不是在 `_command_args()` 里）：拼参数是纯函数，写盘是副作用。
        self._refresh_roster_from_provider()
        self._write_roster()

        self._start_count += 1
        self.log.appendPlainText(f"—— 第 {self._start_count} 次启动（{datetime.now():%H:%M:%S}）——")
        self._output_buffer = ""
        self._banner_scheme = None
        self._banner_url = None
        self._monitor_url = None
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._ready = False
        self.lbl_monitor.setText("监考页：未启动")
        self.btn_show_token.setChecked(False)
        for btn in (self.btn_open_monitor, self.btn_copy_monitor, self.btn_show_token):
            btn.setEnabled(False)
        self.proc.start(str(server), self._command_args()[1:])
        self._process_started = True
        # 运行中禁掉所有会影响进程行为的输入：改了不生效，还会误导（见 _set_inputs_enabled）。
        self._set_inputs_enabled(False)
        self.btn_start.setEnabled(False)
        self.btn_stop.setEnabled(True)
        self.lbl_url.setText("正在启动…（等服务就绪）")
        self.lbl_url_warn.setVisible(False)
        self._ready_timer.start(READY_TIMEOUT_MS)

    def is_running(self) -> bool:
        """服务是否在运行（含「已就绪但进程仍在跑」）。主窗口用它决定要不要拦退出。"""
        return self._ready or self.proc.state() != QProcess.ProcessState.NotRunning

    def _on_stop_clicked(self) -> None:
        """「停止」按钮：服务已就绪时先确认——考试中途误点会让全班断连。"""
        if self._ready:
            answer = QMessageBox.question(
                self,
                "确认停止网页考试服务？",
                "停止后**学生将立即断连**，正在作答的内容可能来不及保存。\n\n确定停止吗？",
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
                QMessageBox.StandardButton.No,
            )
            if answer != QMessageBox.StandardButton.Yes:
                return
        self.stop_server()

    def shutdown(self) -> None:
        """程序化收尾：主窗口已经确认过退出/切工程，这里不再弹二次确认。

        为什么单独开一个入口：`closeEvent` 承担的是「老师手动关窗」的确认；
        主窗口 `_confirm_discard()` 已经问过一次，若再走 `close()` 会连问两遍。
        """
        self._ready = False
        self._process_started = False
        self.stop_server()

    def stop_server(self) -> None:
        self._ready_timer.stop()
        if self.proc.state() != QProcess.ProcessState.NotRunning:
            self.proc.terminate()
            if not self.proc.waitForFinished(5000):
                self.proc.kill()

    # -- 事件 -------------------------------------------------------------

    def _on_started(self) -> None:
        # 进程起来了，但端口还没绑定：地址等「考试服务已启动」再显示。
        self.lbl_url.setText("正在启动…（等服务就绪）")

    def _on_error(self, err) -> None:
        """进程级错误（最常见：`FailedToStart`——被杀软拦截 / 缺运行库 / 文件损坏）。

        v1.10.3 之前这里把 `ProcessError` 整个丢掉：日志区可能是空的，老师看到
        「启动失败，见下方日志」却无日志可看。现在把 `errorString()` 与可操作建议写进日志。
        """
        self._ready_timer.stop()
        detail = self.proc.errorString()
        reason = ""
        if err == QProcess.ProcessError.FailedToStart:
            reason = (
                "无法启动 exam-server：常见原因是杀毒软件拦截、文件损坏或被单独拷贝走、"
                "缺少运行库。请从发布包重新解压，并把该目录加入杀毒软件白名单后重试。"
            )
        elif err == QProcess.ProcessError.Crashed:
            reason = "exam-server 异常崩溃。请查看下方日志末尾的报错；重复出现请把日志发给维护者。"
        self._log_gui(f"⚠ 服务进程错误：{detail or err}")
        if reason:
            self._log_gui(reason)
        self.lbl_url.setText("启动失败，见下方日志")
        self.lbl_url_warn.setVisible(False)
        self._set_inputs_enabled(True)
        self.btn_start.setEnabled(True)
        self.btn_stop.setEnabled(False)

    def _on_finished(self) -> None:
        self._ready_timer.stop()
        # 先记下「这次跑起来过没有」：`_ready` 下面就被重置了，而退出码要结合它才能分辨
        # 「跑起来后被停掉」与「压根没起来」。后者最常见的原因就是外部证书自检失败
        # （私钥不配套 / 缺 serverAuth / 链不可信），日志里已经打了 `✗ …`，
        # 状态行如果只说「已停止」，老师会以为是自己点错了。
        was_ready = self._ready
        exit_code = self.proc.exitCode()
        crashed = self.proc.exitStatus() == QProcess.ExitStatus.CrashExit
        self._ready = False
        self._process_started = False
        self._set_inputs_enabled(True)
        self.btn_start.setEnabled(True)
        self.btn_stop.setEnabled(False)
        for btn in (self.btn_open_monitor, self.btn_copy_monitor):
            btn.setEnabled(False)
        if crashed:
            # 考试中途服务崩掉与「老师点停止」必须区分开：前者学生是被动断连，
            # 老师完全可能没注意到（对话框是非模态的），要红字提示。
            self.lbl_url.setText(f"服务异常退出（崩溃，退出码 {exit_code}），见下方日志")
            self._log_gui(f"⚠ 服务进程异常退出（崩溃，退出码 {exit_code}）")
        elif not was_ready and exit_code != 0:
            self.lbl_url.setText(f"启动失败（退出码 {exit_code}），见下方日志")
        elif was_ready and exit_code != 0:
            self.lbl_url.setText(f"服务异常退出（退出码 {exit_code}），见下方日志")
            self._log_gui(f"⚠ 服务进程退出码 {exit_code}（不是正常停止）")
        else:
            self.lbl_url.setText("已停止")
        self._refresh_url_warning()

    def _on_ready_timeout(self) -> None:
        if self._ready:
            return
        self.lbl_url.setText("启动超时：见下方日志")
        self._refresh_url_warning()
        self._log_gui(
            "⚠ 30 秒内没有等到「考试服务已启动」。若日志里是时间校验失败，"
            "把「时间校验」调成 warn 或 off 再试；若是端口占用，换一个端口。"
        )

    def _decode_chunk(self, data: bytes) -> str:
        """跨数据块解码（不按块 `decode(..., "replace")`，否则汉字的 3 字节被切开就成乱码）。"""
        try:
            return self._decoder.decode(data)
        except UnicodeDecodeError:
            # 增量解码理论上不会抛（errors="replace"）；保留一道路径以免实现变化时崩溃。
            return data.decode("utf-8", "replace")

    def _read_output(self) -> None:
        text = self._decode_chunk(bytes(self.proc.readAllStandardOutput()))
        if text:
            self._consume_output(text)

    def _consume_output(self, text: str) -> None:
        """把服务端输出喂进来：写日志 + 检测就绪 + 记录横幅地址/监考页。

        抽成独立方法是为了让测试不必真的拉起进程：直接喂一段真实日志即可验证
        「就绪前不显示地址、就绪后显示地址」。
        """
        if not text:
            return
        self.log.appendPlainText(text.rstrip())
        self._output_buffer += text
        # 记下服务端**实际**用的 scheme：地址必须以它为准，而不是看勾选框
        # （勾选框只影响下一次启动，运行中改它不会改变已在跑的进程）。
        scheme = re.search(r"(https?)://", text)
        if scheme:
            self._banner_scheme = scheme.group(1)
        # v1.10.3：地址以横幅里的**完整 URL** 为唯一权威。GUI 自己再探测一次会让
        # 「日志里的横幅」与「界面上的地址」在启动瞬间网络变化时不一致。
        banner = _RE_READY_URL.search(self._output_buffer)
        if banner:
            self._banner_url = banner.group(1)
        monitor = _RE_MONITOR_URL.search(self._output_buffer)
        if monitor and self._monitor_url is None:
            self._monitor_url = monitor.group(1)
            self._show_monitor_url()
        if not self._ready and is_ready(self._output_buffer):
            self._ready = True
            self._ready_timer.stop()
            self._refresh_url()

    def _show_monitor_url(self) -> None:
        """显示监考页地址：默认遮罩令牌，教师主动勾选后才显示完整令牌。

        为什么默认遮罩：教师机常接投影/屏幕共享，完整令牌被看到等于把
        "替学生收卷/终止"的权限给了在场所有人（UX P3-15）。「复制监考地址」
        始终复制完整 URL，需要时点按钮即可。
        """
        if self._monitor_url is None:
            self.lbl_monitor.setText("监考页：未启动")
            self.lbl_monitor.setToolTip("")
            for btn in (self.btn_open_monitor, self.btn_copy_monitor, self.btn_show_token):
                btn.setEnabled(False)
            return
        shown = (
            self._monitor_url
            if self.btn_show_token.isChecked()
            else mask_monitor_token(self._monitor_url)
        )
        self.lbl_monitor.setText(f"监考页：{shown}")
        self.lbl_monitor.setToolTip(
            "监考页地址含一次性令牌，只发给监考老师。\n"
            "界面默认遮罩令牌；点「复制监考地址」得到完整地址。\n"
            "令牌也保存在「答题卡目录/monitor.token」里，重启后 URL 不变。"
        )
        for btn in (self.btn_open_monitor, self.btn_copy_monitor, self.btn_show_token):
            btn.setEnabled(True)

    def _refresh_url(self) -> None:
        """刷新学生访问地址：**优先用服务端横幅里的完整 URL**。

        横幅是唯一权威（v1.10.3 起服务端会按 `--advertise-host` / 实际监听地址生成它）；
        只有解析不到时（老版服务端 / 测试喂入的残缺日志）才用 `advertised_host` 兜底。
        `advertised_host` 返回 None 时**不再编造 127.0.0.1**，而是提示手填。
        """
        if not self._ready:
            return
        if self._banner_url:
            self.lbl_url.setText(self._banner_url)
        else:
            if self._banner_scheme is None:
                tls = self.chk_tls.isChecked()
            else:
                tls = self._banner_scheme != "http"
            host = advertised_host(self._bind(), self._advertise_override())
            if host is None:
                self.lbl_url.setText("未能自动探测局域网地址，无法生成学生访问地址")
            else:
                self.lbl_url.setText(access_url(self.spin_port.value(), host, tls=tls))
        self._refresh_url_warning()

    def _on_tls_clicked(self, checked: bool) -> None:
        """关闭 HTTPS 是危险方向：明文下同网段可抓到答案、PIN 与 cookie。

        确认挂在 `clicked`（用户动作）而不是 `toggled`：AGENTS §7.6 明确要求这一点——
        `toggled` 在程序化 `setChecked(...)` 时也会触发，等于把「危险确认」绑到了
        非用户动作上。`clicked(bool)` 的参数是**点击后的状态**，所以拒绝时要把勾复原。
        """
        if checked:
            self._sync_cert_state()
            self._refresh_url()
            return
        answer = QMessageBox.question(
            self,
            "确认关闭 HTTPS？",
            "关闭后学生与教师机之间是**明文 HTTP**：同一局域网内任何人都能抓到学生的"
            "作答、PIN 与会话 cookie。\n\n只应在排障（或设备无法绕过证书警告）时临时关闭。\n"
            "确定关闭 HTTPS 吗？",
            QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
            QMessageBox.StandardButton.No,
        )
        if answer == QMessageBox.StandardButton.Yes:
            # 明文模式没有证书：把证书区域整体禁用（不隐藏，让老师看到它为什么不生效）。
            self._sync_cert_state()
            self._refresh_url()
            return
        # 用户拒绝：把勾复原。blockSignals 防「setChecked 又触发 toggled」的递归弹窗。
        self.chk_tls.blockSignals(True)
        self.chk_tls.setChecked(True)
        self.chk_tls.blockSignals(False)
        self._sync_cert_state()

    def _copy_url(self) -> None:
        """复制学生访问地址；回环地址要二次确认（避免把 127.0.0.1 发给全班）。"""
        from PySide6.QtWidgets import QApplication

        text = self.lbl_url.text()
        if not re.match(r"https?://", text):
            return
        if self._url_is_loopback():
            answer = QMessageBox.question(
                self,
                "确认复制本机地址？",
                "当前显示的是**本机地址**，学生打不开。确定要复制吗？",
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
                QMessageBox.StandardButton.No,
            )
            if answer != QMessageBox.StandardButton.Yes:
                return
        QApplication.clipboard().setText(text)
        self._log_gui(f"已复制学生访问地址：{text}")

    def _copy_monitor_url(self) -> None:
        from PySide6.QtWidgets import QApplication

        if not self._monitor_url:
            return
        QApplication.clipboard().setText(self._monitor_url)
        self._log_gui("已复制监考页地址（含令牌，只发给监考老师）")

    def _open_monitor_page(self) -> None:
        if not self._monitor_url:
            return
        QDesktopServices.openUrl(QUrl(self._monitor_url))

    def closeEvent(self, event) -> None:  # noqa: N802 - Qt 约定
        """关闭对话框：服务已就绪时先确认——关窗等于停服，学生立即断连。"""
        self._ready_timer.stop()
        # 只在「服务已就绪」时确认：正在启动/启动失败时关窗不会中断任何学生，
        # 而测试环境没有真实进程，若仅据 `_process_started` 弹框会把 pytest 挂死。
        if self._ready and self._process_started:
            answer = QMessageBox.question(
                self,
                "确认关闭网页考试？",
                "关闭这个窗口会**停止网页考试服务**，学生将立即断连。\n\n"
                "确定关闭吗？（想保留服务请点「取消」，把窗口最小化即可）",
                QMessageBox.StandardButton.Yes | QMessageBox.StandardButton.No,
                QMessageBox.StandardButton.No,
            )
            if answer != QMessageBox.StandardButton.Yes:
                event.ignore()
                return
        self.stop_server()
        super().closeEvent(event)
