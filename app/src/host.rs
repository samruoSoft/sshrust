//! 每连接宿主 Entity（SessionHost）：一个 SSH 连接的全部状态与行为。
//!
//! 架构定位（「壳 × 宿主」）：主窗口 tab 与独立连接窗只是同一宿主的两个
//! 「壳」，连接的一切——终端实体、会话句柄、目录树、传输列表、系统/进程
//! 探针、连接日志——都挂在 SessionHost 上随连接移动（移动语义：同一时刻
//! 只被一个窗口渲染，见 popped.rs 模块注释的可行性依据）。
//!
//! - **数据面探针的零流量闸门**：壳把「正在显示本宿主的哪些页」写进
//!   [`SessionHost::interest`]（主窗 = 激活 tab + 右面板开合/页选；连接窗
//!   = 自身面板状态），宿主的 1s ticker 只对有 interest 的页发探针；
//!   传输速度差分恒跑（后台传输也要刷新进度）。
//! - **对壳的通知链**：宿主数据变化 `cx.notify()` → 观察它的壳重绘；
//!   需要壳出手的事（挂菜单浮层/弹覆盖确认/浮条提示/会话结束收尾）走
//!   [`HostEvent`] 事件，正在承载它的壳订阅并处理。
//! - **与主窗的残余耦合**（有意保留，见各处注释）：go_live 取终端外观
//!   快照、规格回写 DB、上传/下载记忆目录——都经 `main: WeakEntity<AppUi>`
//!   完成（AppUi 实体随 app 生命周期常驻，见 main.rs 的 Dock 重开设计）。
//!
//! 目录同步链路（cd 跟随）、ls 解析、SFTP 传输、探针差分等具体逻辑在
//! 各自面板文件（dir_panel / transfer / sysinfo / procs / netinfo）的
//! `impl SessionHost` 块里，本文件只放宿主本体与连接生命周期。

use std::time::Instant;

use gpui::{prelude::*, px, rgb, App, AnyElement, Context, Entity, EventEmitter, WeakEntity};

use gpui_terminal::{TerminalConfig, TerminalView};

use sshrust_core::session::open_session_traced;
use sshrust_core::{ConnectParams, ConnectStep, Session, SessionEvent, Transport};

use crate::dir_panel::DirTree;
use crate::netinfo::NetInfo;
use crate::procs::ProcState;
use crate::security_panel::SecState;
use crate::sysinfo::SysInfo;
use crate::theme::{self, PalFx};
use crate::transfer::TransferItem;
use ui_kit::pro::scroll_area::ScrollAreaState;
use ui_kit::pro::tree::{TreeEvent, TreeState};

/// 连接状态（原 AppUi::TabKind 迁入；宿主离开主窗 tab 栏后不再是「tab」，
/// 但状态机不变：Connecting → Live ⇄ Failed，重试回 Connecting）。
#[derive(Clone)]
pub(crate) enum TabKind {
    Connecting { params: ConnectParams },
    Live {
        term: Entity<TerminalView>,
        session: Session,
        opened_at: Instant,
    },
    Failed { params: ConnectParams, error: String },
}

/// 宿主 → 壳的事件（谁承载谁处理：主窗 AppUi / 连接窗 ConnectionWindow）。
pub(crate) enum HostEvent {
    /// 目录树右键（树节点 id + 屏幕位置；壳解析路径挂菜单浮层）。
    DirMenu { id: Option<usize>, position: gpui::Point<gpui::Pixels> },
    /// 上传覆盖确认（壳弹 modal；确认后调 [`SessionHost::enqueue_uploads`]）。
    ConfirmOverwrite { files: Vec<std::path::PathBuf>, remote_dir: String, conflicts: usize },
    /// 浮条提示（如「当前目录未知」）。
    Notice(String),
    /// 会话已连上（宿主已转 Live；主窗刷新侧栏圆点/专用命令组——连接发起时
    /// 那次刷新还是「连接中」态，专用命令组为空）。
    Live,
    /// 会话已断开（宿主已转 Failed；主窗刷新侧栏圆点，连接窗并回主窗）。
    Closed { reason: String },
}

/// 某 shell 当前正在显示本宿主的哪些面板页（零流量闸门）。
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(crate) struct Interest {
    pub dir: bool,
    pub sys: bool,
    pub procs: bool,
    pub security: bool,
}

pub(crate) struct SessionHost {
    pub(crate) id: u64,
    pub(crate) title: String,
    /// 服务器图标名（与侧栏节点一致）；None = 回退状态圆点。
    pub(crate) icon: Option<String>,
    pub(crate) kind: TabKind,
    /// 主窗宿主引用（终端外观快照 / DB 设置读写 / 规格回写，见模块注释）。
    pub(crate) main: WeakEntity<crate::app_ui::AppUi>,

    // —— 目录面板（dir_panel.rs） ——
    /// 目录面板数据（cwd / 清单缓存 / 取数中 / 错误）。
    pub(crate) dir: DirTree,
    /// 目录树组件（每宿主一棵：切 tab 不重建，随宿主进连接窗）。
    pub(crate) dir_tree: Entity<TreeState>,
    /// 目录树 id → (路径, 是否目录)（展开懒加载/右键菜单定位用）。
    pub(crate) dir_paths: std::collections::HashMap<usize, (String, bool)>,

    // —— 文件传输（transfer.rs） ——
    pub(crate) transfers: Vec<TransferItem>,
    pub(crate) transfer_scroll: Entity<ScrollAreaState>,

    // —— 系统信息 / 进程（sysinfo.rs / procs.rs） ——
    pub(crate) sys: SysInfo,
    pub(crate) sys_scroll: Entity<ScrollAreaState>,
    pub(crate) proc: ProcState,
    pub(crate) procs_scroll: Entity<ScrollAreaState>,
    pub(crate) procs_detail_scroll: Entity<ScrollAreaState>,
    /// 进程页虚拟滚动偏移（px；渲染期换算可视行窗口）。
    pub(crate) procs_scroll_y: f32,

    // —— 安全面板（security_panel.rs） ——
    pub(crate) sec: SecState,
    pub(crate) sec_scroll: Entity<ScrollAreaState>,
    pub(crate) sec_detail_scroll: Entity<ScrollAreaState>,

    // —— 其他 ——
    /// P2P 网络探测（iroh 连接成功后由 netinfo::probe 常驻轮询填充）。
    pub(crate) net: Option<NetInfo>,
    /// 连接过程日志：(距发起连接的毫秒, 阶段)。
    pub(crate) connect_log: Vec<(u32, ConnectStep)>,
    /// 面板可见性闸门（由承载壳维护，见 [`Interest`]）。
    pub(crate) interest: Interest,
}

impl EventEmitter<HostEvent> for SessionHost {}

/// 每宿主滚动条 owner id：`host_id*8 + 0..5`（避开主窗固定 1..7；
/// 连接窗终端滚动另用 1_000_000+id，三者互不碰撞）。
fn scroll_owner(host_id: u64, k: u64) -> usize {
    (host_id * 8 + k) as usize
}

impl SessionHost {
    pub(crate) fn new(
        id: u64,
        title: String,
        icon: Option<String>,
        kind: TabKind,
        main: WeakEntity<crate::app_ui::AppUi>,
        cx: &mut Context<Self>,
    ) -> Self {
        let host_key = match &kind {
            TabKind::Connecting { params } | TabKind::Failed { params, .. } => {
                format!("{}:{}", params.host, params.port)
            }
            TabKind::Live { session, .. } => format!("{}:{}", session.params.host, session.params.port),
        };
        // 目录树（每宿主一棵；展开懒加载经宿主自订阅分发）。
        let dir_tree = cx.new(|cx| {
            let mut t = TreeState::new(cx);
            t.set_metrics(24., 12., cx);
            t
        });
        cx.subscribe(&dir_tree, |h, _, ev: &TreeEvent, cx| h.on_dir_tree_event(ev, cx))
            .detach();
        let transfer_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 0)));
        let sys_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 1)));
        let procs_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 2)));
        let procs_detail_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 3)));
        let sec_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 4)));
        let sec_detail_scroll = cx.new(|_| ScrollAreaState::new(scroll_owner(id, 5)));
        // 滚动条显隐/锚点变化 → 宿主 notify → 承载壳重绘。
        cx.observe(&transfer_scroll, |_, _, cx| cx.notify()).detach();
        cx.observe(&sys_scroll, |_, _, cx| cx.notify()).detach();
        cx.observe(&procs_scroll, |_, _, cx| cx.notify()).detach();
        cx.observe(&procs_detail_scroll, |_, _, cx| cx.notify()).detach();
        cx.observe(&sec_scroll, |_, _, cx| cx.notify()).detach();
        cx.observe(&sec_detail_scroll, |_, _, cx| cx.notify()).detach();

        let this = Self {
            id,
            title,
            icon,
            kind,
            main,
            dir: DirTree::new(host_key),
            dir_tree,
            dir_paths: Default::default(),
            transfers: Vec::new(),
            transfer_scroll,
            sys: SysInfo::new(),
            sys_scroll,
            proc: ProcState::new(),
            procs_scroll,
            procs_detail_scroll,
            procs_scroll_y: 0.,
            sec: SecState::new(),
            sec_scroll,
            sec_detail_scroll,
            net: None,
            connect_log: Vec::new(),
            interest: Interest::default(),
        };
        this.spawn_ticker(cx);
        this
    }

    // ---------- 状态查询 ----------

    /// 活跃会话句柄（None = 连接中/已断开）。
    pub(crate) fn live_session(&self) -> Option<Session> {
        match &self.kind {
            TabKind::Live { session, .. } => Some(session.clone()),
            _ => None,
        }
    }

    /// 连接参数（Connecting/Live/Failed 三态都带；UI 取 host:port 用）。
    pub(crate) fn params(&self) -> ConnectParams {
        match &self.kind {
            TabKind::Connecting { params } | TabKind::Failed { params, .. } => params.clone(),
            TabKind::Live { session, .. } => session.params.clone(),
        }
    }

    /// tab 前缀状态点的颜色。
    pub(crate) fn state_dot(&self, pal: &PalFx) -> u32 {
        match &self.kind {
            TabKind::Connecting { .. } => pal.warn,
            TabKind::Live { .. } => pal.ok,
            TabKind::Failed { .. } => pal.error,
        }
    }

    /// 状态文字（会话状态页）。
    pub(crate) fn state_text(&self, pal: &PalFx, loc: crate::i18n::Locale) -> (u32, &'static str) {
        match &self.kind {
            TabKind::Connecting { .. } => {
                (pal.warn, crate::i18n::tl(loc, crate::i18n::Tr::TabConnecting))
            }
            TabKind::Live { .. } => (pal.ok, crate::i18n::tl(loc, crate::i18n::Tr::TabConnected)),
            TabKind::Failed { .. } => {
                (pal.error, crate::i18n::tl(loc, crate::i18n::Tr::TabDisconnected))
            }
        }
    }

    /// 壳面板状态变化时更新闸门；页面（重新）可见立即补取数/补探针。
    pub(crate) fn set_interest(&mut self, i: Interest, cx: &mut Context<Self>) {
        self.interest = i;
        if i.dir {
            self.maybe_fetch_dir(cx);
        }
        if i.sys {
            self.maybe_probe_sysinfo(cx);
        }
        if i.procs {
            self.maybe_probe_procs(cx);
        }
        if i.security {
            self.maybe_probe_security(cx);
        }
    }

    // ---------- 连接生命周期 ----------

    /// 后台执行连接（原 AppUi::connect_tab 主体）：各阶段实时入 connect_log，
    /// 成功 go_live、失败转 Failed。宿主在连接期间被丢弃（tab 关闭）时，
    /// 弱引用更新失败 → OpenedSession 随手 drop → 会话自动关闭。
    pub(crate) fn connect(&mut self, cx: &mut Context<Self>) {
        let TabKind::Connecting { params } = &self.kind else { return };
        let params = params.clone();
        self.connect_log.clear();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            let (step_tx, mut step_rx) = tokio::sync::mpsc::unbounded_channel::<ConnectStep>();
            let started = std::time::Instant::now();
            let record = |step: ConnectStep, cx: &mut gpui::AsyncApp| {
                let ms = started.elapsed().as_millis() as u32;
                let _ = this.update(cx, |h: &mut SessionHost, cx| {
                    h.connect_log.push((ms, step));
                    cx.notify();
                });
            };
            let mut task = super::RUNTIME
                .get()
                .expect("tokio runtime")
                .spawn(open_session_traced(params.clone(), Some(step_tx)));
            // 进度事件与连接结果并发汇流：步骤实时落日志，通道关闭即收尾。
            let result = loop {
                tokio::select! {
                    step = step_rx.recv() => match step {
                        Some(step) => record(step, cx),
                        None => break task.await.expect("join open_session"),
                    },
                    res = &mut task => break res.expect("join open_session"),
                }
            };
            while let Ok(step) = step_rx.try_recv() {
                record(step, cx);
            }

            let _ = this.update(cx, |h: &mut SessionHost, cx| {
                match result {
                    Ok(opened) => h.go_live(opened, cx),
                    Err(e) => {
                        // 失败保留过程日志（失败页展示，便于定位卡在哪个阶段）。
                        h.kind = TabKind::Failed { params, error: e.to_string() };
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 连接成功：创建终端实体（cwd 回调指向宿主）、订阅会话关闭、转 Live；
    /// iroh 会话另起网络探测（链路/双端出口/RTT 常驻轮询）。
    fn go_live(&mut self, opened: sshrust_core::session::OpenedSession, cx: &mut Context<Self>) {
        let session = opened.session;
        // 终端外观是全局设置（AppUi 持有），此处取快照；主窗亡（理论上不发生，
        // 见模块注释）回退默认配置。
        let config: TerminalConfig = self
            .main
            .upgrade()
            .map(|m| m.read(cx).terminal_config(cx))
            .unwrap_or_default();
        let writer = session.writer();
        let reader = opened.reader;
        let resize_session = session.clone();
        // cwd 跟随（OSC 7 / 提示符识别，fork 侧双来源）→ 目录面板；
        // 回调经弱引用回宿主，无论宿主在主窗还是连接窗都生效。
        let host_cwd = cx.entity().downgrade();
        let term = cx.new(|cx| {
            TerminalView::new(writer, reader, config, cx)
                .with_resize_callback(move |cols, rows| resize_session.resize(cols as u16, rows as u16))
                .with_cwd_callback(move |cx, path| {
                    let _ = host_cwd.update(cx, |h, cx| h.on_cwd(&path, cx));
                })
        });

        // 会话关闭 → 转 Failed + 通知壳（主窗刷侧栏圆点 / 连接窗并回）。
        let mut events = opened.events;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            while let Some(ev) = events.recv().await {
                if matches!(ev, SessionEvent::Closed { .. }) {
                    let _ = this.update(cx, |h, cx| {
                        let reason =
                            crate::i18n::t(cx, crate::i18n::Tr::ReasonConnClosed).to_string();
                        h.mark_closed(&reason, cx);
                    });
                    break;
                }
            }
        })
        .detach();

        // P2P 网络探测（链路 / 双端出口 / RTT 常驻轮询；宿主被丢弃时自停）。
        if let Transport::Iroh { relay, token } = session.params.transport.clone() {
            let node = session.params.host.clone();
            let probe_session = session.clone();
            self.net = Some(NetInfo::default());
            cx.spawn(async move |this, cx| {
                crate::netinfo::probe(node, relay, token, probe_session, this, cx).await;
            })
            .detach();
        }
        self.kind = TabKind::Live { term, session, opened_at: Instant::now() };
        // 连接成功即收掉过程日志（失败页不再需要）。
        self.connect_log.clear();
        // 通知壳刷新（侧栏在线圆点 / 专用命令组随当前服务器加载）。此处处在
        // 宿主 update 闭包内，不能直接回主窗刷树（refresh_tree 会回读本宿主）；
        // 走事件，订阅方在租约释放后执行。
        cx.emit(HostEvent::Live);
        // 初始 cwd 兜底（目录页可见与否由 interest 闸门控制实际取数）。
        self.maybe_fetch_dir(cx);
    }

    /// 会话结束（服务端断开 / 手动断开）：Live → Failed，通知壳收尾。
    pub(crate) fn mark_closed(&mut self, reason: &str, cx: &mut Context<Self>) {
        if let TabKind::Live { session, .. } = &self.kind {
            let params = session.params.clone();
            self.kind = TabKind::Failed { params, error: reason.to_string() };
            cx.emit(HostEvent::Closed { reason: reason.to_string() });
            cx.notify();
        }
    }

    /// 手动断开（ Disconnect 按钮）：关会话，Closed 事件走统一收尾路径。
    pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {
        if let Some(session) = self.live_session() {
            let reason = crate::i18n::t(cx, crate::i18n::Tr::ReasonManualDisconnect).to_string();
            session.close();
            // close 后 supervise 发出 Closed 事件由监听任务转 mark_closed；
            // 事件未到前先把状态落下（Closed 分支对非 Live 是 no-op）。
            self.mark_closed(&reason, cx);
        }
    }

    /// 失败页「重连」：Failed → Connecting 后重走连接。
    pub(crate) fn retry(&mut self, cx: &mut Context<Self>) {
        let params = match &self.kind {
            TabKind::Failed { params, .. } | TabKind::Connecting { params } => params.clone(),
            _ => return,
        };
        self.kind = TabKind::Connecting { params };
        cx.notify();
        self.connect(cx);
    }

    /// 关闭宿主（tab 关闭 / 断开并移除）：关会话 + 撤销在途传输。
    pub(crate) fn shutdown(&mut self) {
        if let Some(session) = self.live_session() {
            session.close();
        }
        for it in &self.transfers {
            it.ticket.cancel();
        }
    }

    // ---------- 1s ticker ----------

    /// 每宿主一个 ticker（替代原 AppUi 全局 ticker）：Live 时按 interest
    /// 驱动探针，传输速度差分恒跑（后台传输也要进度）；宿主被丢弃即自停。
    fn spawn_ticker(&self, cx: &mut Context<Self>) {
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let Ok(()) = this.update(cx, |h, cx| {
                    if !matches!(h.kind, TabKind::Live { .. }) {
                        return;
                    }
                    if h.interest.sys {
                        h.maybe_probe_sysinfo(cx);
                    }
                    if h.interest.procs {
                        h.maybe_probe_procs(cx);
                    }
                    if h.interest.security {
                        h.maybe_probe_security(cx);
                    }
                    h.tick_transfers(cx);
                    // 有可见面板或有跑动中的传输才重绘（对齐原「right_open 才
                    // notify」的克制；传输跑动时即使面板收起也要差分速度）。
                    let busy_transfer = h
                        .transfers
                        .iter()
                        .any(|it| !it.ticket.is_finished());
                    if h.interest != Interest::default() || busy_transfer {
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        })
        .detach();
    }

    // ---------- 连接过程日志 / P2P 网络（渲染辅助，主窗与连接窗共用） ----------

    /// 连接过程日志框（连接中/失败页共用）：等宽多行，新行自底增长。
    pub(crate) fn render_connect_log(&self, cx: &App) -> AnyElement {
        use gpui::{div, IntoElement, Styled};
        let pal = theme::current(cx);
        if self.connect_log.is_empty() {
            return div().into_any_element();
        }
        let params = self.params();
        let loc = crate::i18n::current(cx);
        let mut lines = div().flex().flex_col().gap(gpui::px(2.));
        for (ms, step) in &self.connect_log {
            lines = lines
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .w(gpui::px(44.))
                                .flex_none()
                                .text_color(rgb(pal.dim))
                                .child(theme::fmt_step_ms(*ms)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_color(rgb(match step {
                                    ConnectStep::Done => pal.ok,
                                    _ => pal.muted,
                                }))
                                .child(connect_step_text(&params, *step, loc)),
                        ),
                );
        }
        div()
            .id(gpui::SharedString::from(format!("conn-log-{}", self.id)))
            .w(gpui::px(430.))
            .max_h(gpui::px(230.))
            .overflow_hidden()
            .flex()
            .flex_col()
            .justify_end()
            .rounded_md()
            .border_1()
            .border_color(rgb(pal.divider()))
            .bg(pal.surface(pal.panel))
            .p_3()
            .font_family("Menlo")
            .text_size(gpui::px(11.))
            .child(lines)
            .into_any_element()
    }

    /// 状态栏链路标签（仅 P2P 会话）：直连/中继/混合；探测中显示「网络检测中…」。
    pub(crate) fn net_path_chip(&self, cx: &App) -> Option<AnyElement> {
        use gpui::{div, IntoElement, Styled};
        let params = match &self.kind {
            TabKind::Live { session, .. } => &session.params,
            _ => return None,
        };
        if !matches!(params.transport, Transport::Iroh { .. }) {
            return None;
        }
        let pal = theme::current(cx);
        let kit = pal.kit();
        let t = |k: crate::i18n::Tr| crate::i18n::t(cx, k);
        let (label, color, tip) = match self.net.as_ref().and_then(|n| n.path.as_ref()) {
            Some(Ok(p)) => {
                let (label, tip_key) = if p.direct.is_some() && p.relayed {
                    (t(crate::i18n::Tr::NetMixed), crate::i18n::Tr::NetTipMixed)
                } else if p.direct.is_some() {
                    (t(crate::i18n::Tr::NetDirect), crate::i18n::Tr::NetTipDirect)
                } else {
                    (t(crate::i18n::Tr::NetRelay), crate::i18n::Tr::NetTipRelay)
                };
                let color = if p.direct.is_some() && p.relayed {
                    pal.accent
                } else if p.direct.is_some() {
                    pal.ok
                } else {
                    pal.warn
                };
                (label, color, Some(tip_key))
            }
            Some(Err(_)) => (t(crate::i18n::Tr::NetUnknown), pal.dim, None),
            None => (t(crate::i18n::Tr::NetDetecting), pal.dim, None),
        };
        let mut chip =
            div().id(("net-path-chip", self.id as usize)).text_size(px(11.)).text_color(rgb(color));
        if let Some(tip_key) = tip {
            chip = chip.tooltip(move |_, cx| {
                ui_kit::base::tooltip::tip(crate::i18n::t(cx, tip_key), kit, cx)
            });
        }
        Some(chip.child(label).into_any_element())
    }

    /// 会话状态页·P2P 网络行（链路 / 本端 / 对端 / RTT；逐项显示探测进度）。
    pub(crate) fn net_rows(&self, pal: &PalFx, loc: crate::i18n::Locale) -> Vec<AnyElement> {
        use gpui::{div, IntoElement, Styled};
        use crate::i18n::Tr;
        let t = |k: Tr| crate::i18n::tl(loc, k);
        let net = match &self.net {
            Some(n) => n,
            None => return Vec::new(),
        };
        let mut rows = Vec::new();
        let line = |label: &str, value: String, color: u32| {
            div()
                .flex()
                .justify_between()
                .text_size(px(10.5))
                .child(div().text_color(rgb(pal.dim)).child(label.to_string()))
                .child(div().text_color(rgb(color)).child(value))
                .into_any_element()
        };
        // 链路（悬停 tooltip 解释当前模式含义）
        let (value, color, tip_key) = match net.path.as_ref() {
            Some(Ok(p)) => {
                let mut parts: Vec<String> = Vec::new();
                if let Some(d) = &p.direct {
                    parts.push(format!("{} {}", t(Tr::NetDirect), d));
                }
                if p.relayed {
                    parts.push(format!("{} {}", t(Tr::NetRelay), p.relay_url.as_deref().unwrap_or("")));
                }
                let tip_key = if p.direct.is_some() && p.relayed {
                    Tr::NetTipMixed
                } else if p.direct.is_some() {
                    Tr::NetTipDirect
                } else {
                    Tr::NetTipRelay
                };
                (parts.join(" + "), pal.text, Some(tip_key))
            }
            Some(Err(_)) => (t(Tr::NetDetectFail).to_string(), pal.dim, None),
            None => (t(Tr::NetDetecting).to_string(), pal.dim, None),
        };
        let mut path_row = div()
            .id(("net-path-row", self.id as usize))
            .flex()
            .justify_between()
            .text_size(px(10.5))
            .child(div().text_color(rgb(pal.dim)).child(t(Tr::NetPath)))
            .child(div().text_color(rgb(color)).child(value));
        if let Some(k) = tip_key {
            let kit = pal.kit();
            path_row = path_row.tooltip(move |_, cx| {
                ui_kit::base::tooltip::tip(crate::i18n::t(cx, k), kit, cx)
            });
        }
        rows.push(path_row.into_any_element());
        // 本端 / 对端
        for (label, item) in [(t(Tr::NetLocal), &net.local), (t(Tr::NetRemote), &net.remote)] {
            let (value, color) = match item {
                Some(Ok(i)) => (format!("{} · {} · {}", i.ip, i.country, i.isp), pal.muted),
                Some(Err(_)) => (t(Tr::NetDetectFail).to_string(), pal.dim),
                None => (t(Tr::NetDetecting).to_string(), pal.dim),
            };
            rows.push(line(&label, value, color));
        }
        // 会话往返延迟（实测）：中继 ≈ 50ms 级 / 直连 ≈ 10ms 级。
        if let Some(ms) = net.rtt_ms {
            rows.push(line(&t(Tr::NetRtt), format!("{ms} ms"), pal.muted));
        }
        rows
    }
}

/// 阶段文案（带目标/认证方式参数）。
fn connect_step_text(params: &ConnectParams, step: ConnectStep, loc: crate::i18n::Locale) -> String {
    use crate::i18n::Tr;
    let t = |k: Tr| crate::i18n::tl(loc, k).to_string();
    let tf = |k: Tr, args: &[&str]| crate::i18n::tlf(loc, k, args);
    match step {
        ConnectStep::TcpDial => tf(Tr::StepTcp, &[&format!("{}:{}", params.host, params.port)]),
        ConnectStep::IrohEndpoint => t(Tr::StepIrohEndpoint),
        ConnectStep::IrohOnline => t(Tr::StepIrohOnline),
        ConnectStep::IrohConnect => {
            let short: String = params.host.chars().take(8).collect();
            tf(Tr::StepIrohConnect, &[&short])
        }
        ConnectStep::IrohStream => t(Tr::StepIrohStream),
        ConnectStep::SshHandshake => t(Tr::StepSshHandshake),
        ConnectStep::SshAuth => {
            let how = match &params.auth {
                sshrust_core::AuthMethod::Password(_) => t(Tr::AuthPassword),
                sshrust_core::AuthMethod::Key { .. } => t(Tr::AuthKey),
            };
            tf(Tr::StepSshAuth, &[&how])
        }
        ConnectStep::SshChannel => t(Tr::StepSshChannel),
        ConnectStep::SshPty => t(Tr::StepSshPty),
        ConnectStep::Done => t(Tr::StepDone),
    }
}
