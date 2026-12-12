//! 完整功能连接窗：一个宿主（SSH 连接）的独立窗口形态。
//!
//! 与主窗 tab 互为「壳 × 宿主」（见 host.rs 模块注释）：弹出 = 宿主实体从主窗
//! tabs 移到本窗，关闭本窗（红绿灯 / ⌘W / 「并入主窗口」）送回主窗，会话不断、
//! 状态不丢。窗内不只是终端——右侧面板三页（目录/SFTP 传输、系统信息、进程）
//! 与主窗同款，数据与探针都来自宿主自身（interest 闸门由本窗维护）。
//!
//! 分工：
//! - 内容渲染复用 `SessionHost::render_*` 关联函数（与主窗同一份代码）；
//! - 面板布局件（宽度拖柄 / 分割线）是壳状态，本窗自持一份（持久化同一
//!   settings 键，经本窗自己的 Db 短连接写入）；
//! - 会话断开收尾由主窗统一照看（AppUi 保留宿主事件链接：Closed → 关本窗 →
//!   on_window_closed 收回成 Failed tab），本窗订阅 DirMenu/ConfirmOverwrite/
//!   Notice 自理（菜单浮层/覆盖确认挂在本窗）。
//!
//! 可行性依据：gpui 0.2.2 的 FocusHandle 由 App 级注册表分配，实体跨窗口移动
//! 安全（同一时刻只在一个窗口渲染）。

use std::sync::{Arc, Mutex};

use gpui::{
    prelude::*, px, rgb, AnyElement, App, ClickEvent, Context, CursorStyle, Entity,
    IntoElement, MouseButton, MouseDownEvent, ParentElement, Render, Styled, WeakEntity,
    Window, WindowHandle, div,
};

use crate::app_ui::{AppUi, RightPage};
use crate::db::Db;
use crate::host::{HostEvent, Interest, SessionHost, TabKind};
use crate::icons;
use crate::theme::{self, fmt_bytes, fmt_duration};
use ui_kit::pro::scroll_area;

/// 连接窗位置记忆键（x,y,w,h；并入主窗时写入，红叉关窗不落盘——bounds 随
/// 窗口销毁不可读，属已知边界）。
const SETTING_CONNWIN_BOUNDS: &str = "connwin.bounds";

/// 主窗口登记的一条连接窗。
#[derive(Clone)]
pub(crate) struct ConnWin {
    pub window: WindowHandle<ConnectionWindow>,
    pub entity: Entity<ConnectionWindow>,
    /// 弹出的宿主（收回判定用；随登记增删）。
    pub host: crate::app_ui::AnyHost,
    /// 连接键快照 (协议, host, port)：去重/在线判定，避免逐帧读实体。
    pub key: (crate::db::Protocol, String, u16),
}

/// 连接窗自身的右面板宽度拖拽标记（与主窗 RightWidthDrag 分立：gpui 的
/// on_drag_move 按标记类型全局分发，共用会交叉触发）。
#[derive(Clone)]
struct ConnWidthDrag(Arc<Mutex<Option<(f32, f32)>>>);

pub struct ConnectionWindow {
    pub(crate) host: Option<crate::app_ui::AnyHost>,
    main: WeakEntity<AppUi>,
    scroll: Entity<scroll_area::ScrollAreaState>,
    /// 会话已断开的转 Failed 文案（收回主窗口时生效）。
    pub(crate) closed: Option<String>,
    /// 已应用到本窗口的背景效果（render 对账，变化时调 set_background_appearance）。
    applied_fx: theme::BgFx,

    // —— 壳状态（与主窗 AppUi 的对应字段同构；持久化同一 settings 键） ——
    right_open: bool,
    right_page: RightPage,
    right_w: f32,
    right_width_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 目录页传输区高度（分割线拖拽）。
    dir_transfer_h: f32,
    dir_split_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 进程页详情区高度（分割线拖拽）。
    procs_detail_h: f32,
    procs_split_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 打开中的右键菜单浮层（目录树：下载/上传）。
    menu: Option<crate::sidebar::ContextMenu>,
    /// 上传覆盖确认模态。
    confirm_overwrite: Option<crate::transfer::ConfirmOverwrite>,
    /// 顶部浮条提示（宿主 Notice 事件）。
    notice: Option<(String, std::time::Instant)>,
    /// 壳设置持久化（短连接；与主窗同一 DB 文件，busy timeout 兜并发）。
    db: Db,
}

impl ConnectionWindow {
    pub fn new(
        host: crate::app_ui::AnyHost,
        main: WeakEntity<AppUi>,
        scroll_owner: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        let scroll = cx.new(|_| scroll_area::ScrollAreaState::new(scroll_owner));
        cx.observe(&scroll, |_, _, cx| cx.notify()).detach();
        // 宿主数据变化（探针/传输/cwd/断开…）联动本窗重绘。
        // 壳位事件自理（SSH 宿主：目录树右键/覆盖确认/浮条）；
        // RDP 宿主无壳位事件，Closed 由主窗统一处理。
        match &host {
            crate::app_ui::AnyHost::Ssh(h) => {
                cx.observe(h, |_, _, cx| cx.notify()).detach();
                cx.subscribe(h, |this, h, ev: &HostEvent, cx| match ev {
                    HostEvent::DirMenu { id, position } => {
                        this.on_dir_menu(h.clone(), *id, *position, cx)
                    }
                    HostEvent::ConfirmOverwrite { files, remote_dir, conflicts } => {
                        this.confirm_overwrite = Some(crate::transfer::ConfirmOverwrite {
                            modal: ui_kit::base::modal::ModalHandle::new(cx),
                            files: files.clone(),
                            remote_dir: remote_dir.clone(),
                            conflicts: *conflicts,
                            host_id: h.read(cx).id,
                        });
                        cx.notify();
                    }
                    HostEvent::Notice(msg) => this.show_notice(msg.clone(), cx),
                    // 侧栏树归主窗（Live 由主窗统一刷新）；本窗经 observe 重绘。
                    HostEvent::Live => {}
                    HostEvent::Closed { .. } => {}
                })
                .detach();
            }
            crate::app_ui::AnyHost::Rdp(h) => {
                cx.observe(h, |_, _, cx| cx.notify()).detach();
            }
        }
        // 语言/背景/主题即时生效。
        cx.observe_global::<crate::i18n::I18nGlobal>(|_, cx| cx.notify()).detach();
        cx.observe_global::<theme::BgGlobal>(|_, cx| cx.notify()).detach();
        cx.observe_global::<theme::ThemeGlobal>(|_, cx| cx.notify()).detach();

        // 壳状态初值：读全局设置（与主窗共用键；右面板默认展开目录页）。
        let db = Db::open();
        let right_w = db
            .get_setting("right.width")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(theme::RIGHT_W)
            .clamp(theme::RIGHT_MIN_W, theme::RIGHT_MAX_W);
        let dir_transfer_h = db
            .get_setting(crate::dir_panel::SETTING_DIR_TRANSFER_H)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(crate::dir_panel::TRANSFER_DEFAULT_H)
            .max(crate::dir_panel::TRANSFER_MIN_H);
        let procs_detail_h = db
            .get_setting(crate::procs::SETTING_PROCS_DETAIL_H)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(crate::procs::DETAIL_DEFAULT_H)
            .max(crate::procs::DETAIL_MIN_H);
        // SSH 宿主进窗即接管面板闸门（默认目录页可见 → 立即取数）。
        if let crate::app_ui::AnyHost::Ssh(h) = &host {
            let interest = Interest { dir: true, sys: false, procs: false, security: false };
            h.update(cx, |h, cx| h.set_interest(interest, cx));
        }

        Self {
            host: Some(host),
            main,
            scroll,
            closed: None,
            applied_fx: theme::bg_fx(cx),
            right_open: true,
            right_page: RightPage::Dir,
            right_w,
            right_width_drag: Arc::new(Mutex::new(None)),
            dir_transfer_h,
            dir_split_drag: Arc::new(Mutex::new(None)),
            procs_detail_h,
            procs_split_drag: Arc::new(Mutex::new(None)),
            menu: None,
            confirm_overwrite: None,
            notice: None,
            db,
        }
    }

    /// 当前面板状态 → 宿主 interest（SSH 数据面；RDP 无面板数据）。
    fn sync_interest(&mut self, cx: &mut Context<Self>) {
        if let Some(crate::app_ui::AnyHost::Ssh(host)) = self.host.clone() {
            let i = Interest {
                dir: self.right_open && self.right_page == RightPage::Dir,
                sys: self.right_open && self.right_page == RightPage::SysInfo,
                procs: self.right_open && self.right_page == RightPage::Processes,
                security: self.right_open && self.right_page == RightPage::Security,
            };
            host.update(cx, |h, cx| h.set_interest(i, cx));
        }
        cx.notify();
    }

    /// 工具按钮选择右面板页（同主窗交互：点激活中的工具 = 收起面板）。
    fn select_right_page(&mut self, page: RightPage, cx: &mut Context<Self>) {
        if self.right_open && self.right_page == page {
            self.right_open = false;
        } else {
            self.right_open = true;
            self.right_page = page;
        }
        self.sync_interest(cx);
    }

    /// 并回主窗口（⌘W / 按钮 / 断开后调用）：宿主送回主窗口，然后关本窗。
    pub(crate) fn merge_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 记忆窗口位置（红叉路径随窗销毁不可读，属已知边界）。
        let b = window.bounds();
        let bounds = format!(
            "{:.0},{:.0},{:.0},{:.0}",
            f32::from(b.origin.x),
            f32::from(b.origin.y),
            f32::from(b.size.width),
            f32::from(b.size.height)
        );
        self.db.set_setting(SETTING_CONNWIN_BOUNDS, &bounds);
        let host = self.host.take();
        let closed = self.closed.take();
        if let (Some(main), Some(host)) = (self.main.upgrade(), host) {
            let _ = main.update(cx, |ui, cx| ui.reaccept_host(host, closed, cx));
        }
        window.remove_window();
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(host) = &self.host {
            match host {
                crate::app_ui::AnyHost::Ssh(h) => {
                    if let Some(session) = h.read(cx).live_session() {
                        let reason =
                            crate::i18n::t(cx, crate::i18n::Tr::ReasonManualDisconnect).to_string();
                        session.close();
                        self.closed = Some(reason);
                    }
                }
                crate::app_ui::AnyHost::Rdp(h) => {
                    let reason =
                        crate::i18n::t(cx, crate::i18n::Tr::ReasonManualDisconnect).to_string();
                    h.update(cx, |h, cx| h.disconnect(cx));
                    self.closed = Some(reason);
                }
            }
        }
        self.merge_back(window, cx);
    }

    /// 顶部浮条提示（约 3.5 秒后自动消失；与主窗 show_notice 同款视觉）。
    fn show_notice(&mut self, msg: String, cx: &mut Context<Self>) {
        self.notice = Some((msg, std::time::Instant::now()));
        cx.notify();
    }

    /// 目录树右键（宿主事件）：解析树节点 → 菜单目标，挂本窗菜单浮层。
    fn on_dir_menu(
        &mut self,
        host: Entity<SessionHost>,
        id: Option<usize>,
        position: gpui::Point<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let h = host.read(cx);
        let target = match id.and_then(|id| h.dir_paths.get(&id).cloned()) {
            Some((path, true)) => crate::sidebar::MenuTarget::DirDir(path),
            Some((path, false)) => crate::sidebar::MenuTarget::DirFile(path),
            None => match h.dir.cwd.clone() {
                Some(cwd) => crate::sidebar::MenuTarget::DirBlank(cwd),
                None => return,
            },
        };
        self.menu = Some(crate::sidebar::ContextMenu { origin: position, target });
        cx.notify();
    }

    /// 连接窗菜单只服务目录树（下载/上传）；执行作用于本窗宿主。
    fn run_menu_action(&mut self, action: ConnMenuAction, cx: &mut Context<Self>) {
        let Some(crate::app_ui::AnyHost::Ssh(host)) = self.host.clone() else { return };
        match action {
            ConnMenuAction::DirDownload(path) => {
                host.update(cx, |h, cx| h.start_download(&path, cx));
            }
            ConnMenuAction::DirUpload(dir) => {
                host.update(cx, |h, cx| h.start_upload(&dir, cx));
            }
        }
        self.menu = None;
        cx.notify();
    }

    /// 中间区可用宽（扣右侧面板与右缘工具栏；与主窗 center_w 同口径）。
    /// RDP：面板与工具栏皆隐藏，零占位。
    fn center_w(&self, win_w: f32, is_ssh: bool) -> f32 {
        let rp = if is_ssh && self.right_open { self.right_w } else { 0. };
        let tb = if is_ssh { theme::RIGHT_TOOLBAR_W } else { 0. };
        (win_w - rp - tb).max(0.)
    }

    // ---------- 渲染 ----------

    fn render_toolbar(&self, host: &crate::app_ui::AnyHost, w: f32, cx: &Context<Self>) -> AnyElement {
        let pal = theme::current(cx);
        let (title, icon, host_id) = (host.title(cx), host.icon(cx), host.id(cx));
        let target_user = if let crate::app_ui::AnyHost::Ssh(h) = host {
            h.read(cx).live_session().map(|s| {
                format!("{}:{} · {}", s.params.host, s.params.port, s.params.username)
            })
        } else {
            None
        };
        let leading = match icon {
            Some(icon_name) => gpui::svg()
                .path(icons::asset_path(&icon_name))
                .size(px(13.))
                .flex_none()
                .text_color(rgb(pal.ok))
                .into_any_element(),
            None => div().size(px(7.)).flex_none().rounded_full().bg(rgb(pal.ok))
                .into_any_element(),
        };
        div()
            .id("conn-toolbar")
            .absolute()
            .top_0()
            .left_0()
            .w(px(w))
            .h(px(30.))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .bg(pal.surface(pal.panel))
            .border_b_1()
            .border_color(rgb(pal.divider()))
            .child(leading)
            .child(
                div()
                    .text_size(px(12.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(title),
            )
            .when_some(target_user, |d, tu| {
                d.child(div().text_size(px(11.)).text_color(rgb(pal.muted)).child(tu))
            })
            .child(div().flex_1())
            .child(
                div()
                    .id(("btn-merge-back", host_id as usize))
                    .px_2()
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .text_size(px(11.))
                    .text_color(rgb(pal.accent))
                    .border_1()
                    .border_color(rgb(pal.border))
                    .hover(|s| s.border_color(rgb(pal.accent)))
                    .child(crate::i18n::t(cx, crate::i18n::Tr::MergeBack))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.merge_back(window, cx);
                    })),
            )
            .child(
                div()
                    .id(("btn-conn-disconnect", host_id as usize))
                    .px_2()
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .rounded_sm()
                    .text_size(px(11.))
                    .text_color(rgb(pal.error))
                    .border_1()
                    .border_color(rgb(pal.border))
                    .hover(|s| s.border_color(rgb(pal.error)))
                    .child(crate::i18n::t(cx, crate::i18n::Tr::Disconnect))
                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                        this.disconnect(window, cx);
                    })),
            )
            .into_any_element()
    }

    /// 右缘迷你工具栏：目录 / 系统信息 / 进程三页 + 面板开合（同主窗交互）。
    fn render_right_toolbar(&self, win_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = theme::current(cx);
        let kit = pal.kit();
        let dir_active = self.right_open && self.right_page == RightPage::Dir;
        let sys_active = self.right_open && self.right_page == RightPage::SysInfo;
        let procs_active = self.right_open && self.right_page == RightPage::Processes;
        let page_btn = |id: &'static str,
                        icon: &'static str,
                        active: bool,
                        tip: crate::i18n::Tr,
                        page: RightPage,
                        cx: &Context<Self>| {
            let mut b = div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(px(30.))
                .rounded_md()
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                    this.select_right_page(page, cx);
                }))
                .tooltip(move |_, cx| {
                    ui_kit::base::tooltip::tip(crate::i18n::t(cx, tip), kit, cx)
                });
            b = if active {
                b.text_color(rgb(pal.accent)).bg(pal.surface(pal.card))
            } else {
                b.text_color(rgb(pal.muted)).hover(|s| s.bg(pal.surface(pal.card)))
            };
            b.child(crate::app_ui::svg_icon(
                icon,
                15.,
                if active { pal.accent } else { pal.muted },
            ))
            .into_any_element()
        };
        div()
            .id("conn-right-toolbar")
            .absolute()
            .top_0()
            .right_0()
            .w(px(theme::RIGHT_TOOLBAR_W))
            .h(px(win_h))
            .flex()
            .flex_col()
            .items_center()
            .pt(px(6.))
            .gap_1()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .child(page_btn(
                "crt-dir",
                if dir_active { icons::FOLDER_OPEN } else { icons::FOLDER },
                dir_active,
                crate::i18n::Tr::TipToolDir,
                RightPage::Dir,
                cx,
            ))
            .child(page_btn(
                "crt-sys",
                icons::MONITOR,
                sys_active,
                crate::i18n::Tr::TipToolSys,
                RightPage::SysInfo,
                cx,
            ))
            .child(page_btn(
                "crt-sec",
                icons::SHIELD,
                self.right_open && self.right_page == RightPage::Security,
                crate::i18n::Tr::TipToolSec,
                RightPage::Security,
                cx,
            ))
            .child(page_btn(
                "crt-procs",
                icons::ROWS,
                procs_active,
                crate::i18n::Tr::TipToolProcs,
                RightPage::Processes,
                cx,
            ))
            .child(div().flex_1())
            .child({
                let mut b = div()
                    .id("crt-toggle")
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(30.))
                    .rounded_md()
                    .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                        this.right_open = !this.right_open;
                        this.sync_interest(cx);
                    }))
                    .tooltip(move |_, cx| {
                        ui_kit::base::tooltip::tip(
                            crate::i18n::t(cx, crate::i18n::Tr::TipToggleSidebar),
                            kit,
                            cx,
                        )
                    });
                b = if self.right_open {
                    b.text_color(rgb(pal.accent)).bg(pal.surface(pal.card))
                } else {
                    b.text_color(rgb(pal.muted)).hover(|s| s.bg(pal.surface(pal.card)))
                };
                b.child(
                    div()
                        .text_size(px(15.))
                        .text_color(rgb(if self.right_open { pal.accent } else { pal.muted }))
                        .child("◨"),
                )
                .into_any_element()
            })
            .into_any_element()
    }

    /// 中间区：连接中 / 终端 / 失败三态（连接中/失败复用宿主的日志与重试渲染）。
    fn render_center(
        &self,
        host: &crate::app_ui::AnyHost,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pal = theme::current(cx);
        let (w, h): (f32, f32) = {
            let sz = window.viewport_size();
            (sz.width.into(), sz.height.into())
        };
        let center_w = self.center_w(w, matches!(host, crate::app_ui::AnyHost::Ssh(_)));
        let center_h = (h - 30. - 26.).max(0.);
        // RDP 宿主：桌面视图 + 底部状态条（分辨率/断开）。
        if let crate::app_ui::AnyHost::Rdp(rh) = host {
            let hh = rh.read(cx);
            let (title, host_id) = (hh.title.clone(), hh.id);
            return match &hh.kind {
                crate::rdp_host::RdpKind::Connecting { .. } => div()
                    .absolute()
                    .top(px(30.))
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .bg(pal.surface(pal.bg))
                    .child(div().text_size(px(15.)).child(crate::i18n::tf(cx, crate::i18n::Tr::ConnectingTo, &[&title])))
                    .child(hh.render_connect_log(cx))
                    .into_any_element(),
                crate::rdp_host::RdpKind::Live { view, width, height, .. } => div()
                    .absolute()
                    .top(px(30.))
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    .child(view.clone())
                    .child(
                        div()
                            .absolute()
                            .top(px((h - 26.).max(0.)))
                            .left_0()
                            .w(px(center_w))
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_3()
                            .h(px(26.))
                            .bg(pal.surface(pal.panel))
                            .border_t_1()
                            .border_color(rgb(pal.divider()))
                            .child(div().text_size(px(11.)).text_color(rgb(pal.ok)).child("●"))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(pal.muted))
                                    .child(format!("{} · {}x{}", title, width, height)),
                            ),
                    )
                    .into_any_element(),
                crate::rdp_host::RdpKind::Failed { error, .. } => div()
                    .absolute()
                    .top(px(30.))
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .bg(pal.surface(pal.bg))
                    .child(
                        div()
                            .text_size(px(15.))
                            .text_color(rgb(pal.error))
                            .child(crate::i18n::tf(cx, crate::i18n::Tr::ConnFailed, &[&title])),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(pal.muted))
                            .max_w(px(480.))
                            .child(error.clone()),
                    )
                    .child(hh.render_connect_log(cx))
                    .child({
                        let hr = rh.clone();
                        div().flex().gap_3().child(
                            div()
                                .id(("conn-rdp-retry", host_id as usize))
                                .h(px(30.))
                                .px_5()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(rgb(pal.accent))
                                .text_color(rgb(pal.accent_dark))
                                .text_size(px(13.))
                                .hover(|st| st.bg(rgb(pal.accent)))
                                .child(crate::i18n::t(cx, crate::i18n::Tr::Reconnect))
                                .on_click(
                                    move |_ev: &gpui::ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        hr.update(cx, |hh, cx| hh.retry(cx));
                                    },
                                ),
                        )
                    })
                    .into_any_element(),
            };
        }
        let crate::app_ui::AnyHost::Ssh(host) = host else { unreachable!() };
        let (title, host_id, kind) = {
            let hh = host.read(cx);
            (hh.title.clone(), hh.id, hh.kind.clone())
        };
        match kind {
            TabKind::Connecting { .. } => div()
                .absolute()
                .top(px(30.))
                .left_0()
                .w(px(center_w))
                .h(px(center_h))
                .flex()
                .flex_col()
                .gap_3()
                .items_center()
                .justify_center()
                .bg(pal.surface(pal.bg))
                .child(div().text_size(px(15.)).child(crate::i18n::tf(cx, crate::i18n::Tr::ConnectingTo, &[&title])))
                .child(host.read(cx).render_connect_log(cx))
                .into_any_element(),
            TabKind::Live { term, session, opened_at } => {
                let term_handle = term.read(cx).focus_handle().clone();
                if !term_handle.is_focused(window) {
                    window.focus(&term_handle);
                }
                let (down, up) = session.stats.bytes();
                let user = session.params.username.clone();
                let path_chip = host.read(cx).net_path_chip(cx);
                let rtt_ms = host.read(cx).net.as_ref().and_then(|n| n.rtt_ms);
                let term_h = center_h;
                let (offset, max_hist, screen_rows) = term.read(cx).scroll_info();
                let goto = cx.listener({
                    let term = term.clone();
                    move |_this, top_off: &f32, _w, cx| {
                        let (_, max_hist, _) = term.read(cx).scroll_info();
                        let target =
                            (max_hist as f32 - top_off).round().clamp(0., max_hist as f32);
                        term.update(cx, |t, _| t.scroll_to(target as usize));
                        cx.notify();
                    }
                });
                div()
                    .absolute()
                    .top(px(30.))
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    // 不铺底色：终端默认背景自带 alpha（与主窗同款）。
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(center_w))
                            .h(px(term_h))
                            .child(scroll_area::ScrollArea::virtual_y(
                                self.scroll.clone(),
                                term,
                                (max_hist - offset) as f32,
                                max_hist as f32,
                                screen_rows as f32,
                                term_h,
                                move |top: f32, w, cx| goto(&top, w, cx),
                            )
                            .theme(pal.kit())),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px((h - 26.).max(0.)))
                            .left_0()
                            .w(px(center_w))
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_3()
                            .h(px(26.))
                            .bg(pal.surface(pal.panel))
                            .border_t_1()
                            .border_color(rgb(pal.divider()))
                            .child(div().text_size(px(11.)).text_color(rgb(pal.ok)).child("●"))
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(pal.muted))
                                    .child(format!("{} · {}", title, user)),
                            )
                            .children(path_chip)
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(pal.dim))
                                    .child(format!(
                                        "↓ {} ↑ {} · {}",
                                        fmt_bytes(down),
                                        fmt_bytes(up),
                                        fmt_duration(
                                            crate::i18n::current(cx),
                                            opened_at.elapsed().as_secs()
                                        )
                                    )),
                            )
                            .child(div().flex_1())
                            .children(rtt_ms.map(|ms| {
                                let color = if ms <= 30 {
                                    pal.ok
                                } else if ms <= 80 {
                                    pal.warn
                                } else {
                                    pal.error
                                };
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(color))
                                    .child(format!("{ms} ms"))
                                    .into_any_element()
                            })),
                    )
                    .into_any_element()
            }
            TabKind::Failed { error, .. } => div()
                .absolute()
                .top(px(30.))
                .left_0()
                .w(px(center_w))
                .h(px(center_h))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(pal.surface(pal.bg))
                .child(
                    div()
                        .text_size(px(15.))
                        .text_color(rgb(pal.error))
                        .child(crate::i18n::tf(cx, crate::i18n::Tr::ConnFailed, &[&title])),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(pal.muted))
                        .max_w(px(480.))
                        .child(error),
                )
                .child(host.read(cx).render_connect_log(cx))
                .child({
                    let host_retry = host.clone();
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .id(("conn-btn-retry", host_id as usize))
                                .h(px(30.))
                                .px_5()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(rgb(pal.accent))
                                .text_color(rgb(pal.accent_dark))
                                .text_size(px(13.))
                                .hover(|s| s.bg(rgb(pal.accent)))
                                .child(crate::i18n::t(cx, crate::i18n::Tr::Reconnect))
                                .on_click(
                                    move |_ev: &ClickEvent, _w: &mut Window, cx: &mut App| {
                                        host_retry.update(cx, |h, cx| h.retry(cx));
                                    },
                                ),
                        )
                        .child(
                            div()
                                .id(("conn-btn-close", host_id as usize))
                                .h(px(30.))
                                .px_5()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(pal.border))
                                .text_color(rgb(pal.muted))
                                .text_size(px(13.))
                                .hover(|s| s.border_color(rgb(pal.error)))
                                .child(crate::i18n::t(cx, crate::i18n::Tr::Close))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                    // 关闭 = 并回主窗（宿主按 Failed tab 收纳）。
                                    this.merge_back(window, cx);
                                })),
                        )
                })
                .into_any_element(),
        }
    }

    /// 右面板（三页）：内容复用宿主关联渲染；布局件（拖柄/分割线）为本窗壳件。
    fn render_right(
        &self,
        host: Option<&Entity<SessionHost>>,
        win_h: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pal = theme::current(cx);
        let base = div()
            .absolute()
            .top_0()
            .right(px(theme::RIGHT_TOOLBAR_W))
            .w(px(self.right_w))
            .h(px(win_h))
            .flex_col()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .overflow_hidden();
        match self.right_page {
            RightPage::Dir => {
                let transfer_h = self
                    .dir_transfer_h
                    .min(crate::dir_panel::dir_transfer_max_h(win_h));
                base.child(SessionHost::render_dir_title(host, cx))
                    .child(SessionHost::render_dir_path(host, cx))
                    .child(SessionHost::render_dir_area(
                        host,
                        transfer_h + crate::dir_panel::DIR_SPLITTER_H,
                        cx,
                    ))
                    .child(self.render_dir_splitter(transfer_h, cx))
                    .child(SessionHost::render_transfer_list(host, transfer_h, cx))
                    .child(self.render_width_handle(cx))
            }
            RightPage::SysInfo => base
                .child(SessionHost::render_sys_title(host, cx))
                .child(SessionHost::render_sys_area(host, self.right_w, cx))
                .child(self.render_width_handle(cx)),
            RightPage::Security => base
                .child(SessionHost::render_sec_title(host, cx))
                .child(SessionHost::render_sec_area(host, self.right_w, cx))
                .child(self.render_width_handle(cx)),
            RightPage::Processes | RightPage::Sessions => {
                // 连接窗不设会话状态页（状态栏已有该连接统计）；Sessions 不可达，
                // 与 Processes 同渲染保底。
                let detail_h = self
                    .procs_detail_h
                    .min(crate::procs::procs_detail_max_h(win_h));
                base.child(SessionHost::render_procs_title(host, cx))
                    .child(SessionHost::render_procs_header(host, cx))
                    .child(SessionHost::render_procs_area(
                        host, win_h, detail_h, self.right_w, cx,
                    ))
                    .child(self.render_procs_splitter(detail_h, cx))
                    .child(SessionHost::render_procs_detail(
                        host, detail_h, self.right_w, cx,
                    ))
                    .child(self.render_width_handle(cx))
            }
        }
        .into_any_element()
    }

    /// 右面板左缘宽度拖柄（主窗同款；宽度写本窗内存 + 共享设置键）。
    fn render_width_handle(&self, cx: &Context<Self>) -> AnyElement {
        let drag = ConnWidthDrag(self.right_width_drag.clone());
        div()
            .id("conn-right-width-handle")
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w(px(5.))
            .cursor(CursorStyle::ResizeLeftRight)
            .occlude()
            .hover(|s| s.bg(gpui::rgba(0x7aa2f744)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _w, _cx| {
                    let x: f32 = ev.position.x.into();
                    *this.right_width_drag.lock().expect("conn width drag lock") =
                        Some((x, this.right_w));
                }),
            )
            .on_drag(drag, move |_, _, _, cx| cx.new(|_| crate::sidebar::SplitterGhost))
            .on_drag_move(cx.listener(|this, e: &gpui::DragMoveEvent<ConnWidthDrag>, _w, cx| {
                if !e.event.dragging() {
                    *this.right_width_drag.lock().expect("conn width drag lock") = None;
                    return;
                }
                let x: f32 = e.event.position.x.into();
                let state = e.drag(cx).0.clone();
                let mut anchor = state.lock().expect("conn width drag lock");
                let &mut (start_x, start_w) = anchor.get_or_insert((x, this.right_w));
                let w = (start_w + (start_x - x)).clamp(theme::RIGHT_MIN_W, theme::RIGHT_MAX_W);
                if w != this.right_w {
                    this.right_w = w;
                    this.db.set_setting("right.width", &format!("{w}"));
                    cx.notify();
                }
            }))
            .into_any_element()
    }

    /// 目录页树/传输区分割线（主窗同款，作用于本窗高度状态）。
    fn render_dir_splitter(&self, transfer_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = theme::current(cx);
        let drag = crate::dir_panel::DirSplitDrag(self.dir_split_drag.clone());
        div()
            .id("conn-dir-splitter")
            .absolute()
            .bottom(px(transfer_h))
            .left_0()
            .w_full()
            .h(px(crate::dir_panel::DIR_SPLITTER_H))
            .flex()
            .items_center()
            .cursor(CursorStyle::ResizeRow)
            .occlude()
            .child(div().h(px(1.)).w_full().bg(rgb(pal.divider())))
            .hover(|s| s.bg(rgb(pal.border)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _w, _cx| {
                    let y: f32 = ev.position.y.into();
                    *this.dir_split_drag.lock().expect("conn dir split lock") =
                        Some((y, this.dir_transfer_h));
                }),
            )
            .on_drag(drag, move |_, _, _, cx| cx.new(|_| crate::sidebar::SplitterGhost))
            .on_drag_move(cx.listener(
                |this, e: &gpui::DragMoveEvent<crate::dir_panel::DirSplitDrag>, w, cx| {
                    this.on_dir_splitter_drag(e, w, cx);
                },
            ))
            .into_any_element()
    }

    fn on_dir_splitter_drag(
        &mut self,
        e: &gpui::DragMoveEvent<crate::dir_panel::DirSplitDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let y: f32 = e.event.position.y.into();
        let state = e.drag(cx).0.clone();
        let mut anchor = state.lock().expect("conn dir split lock");
        if !e.event.dragging() {
            *anchor = None;
            return;
        }
        let &mut (start_y, start_h) = anchor.get_or_insert((y, self.dir_transfer_h));
        let win_h: f32 = window.viewport_size().height.into();
        let h = (start_h + (start_y - y)).clamp(
            crate::dir_panel::TRANSFER_MIN_H,
            crate::dir_panel::dir_transfer_max_h(win_h),
        );
        if h != self.dir_transfer_h {
            self.dir_transfer_h = h;
            self.db
                .set_setting(crate::dir_panel::SETTING_DIR_TRANSFER_H, &format!("{h}"));
            cx.notify();
        }
    }

    /// 进程页列表/详情分割线（主窗同款）。
    fn render_procs_splitter(&self, detail_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = theme::current(cx);
        let drag = crate::procs::ProcSplitDrag(self.procs_split_drag.clone());
        div()
            .id("conn-procs-splitter")
            .absolute()
            .bottom(px(detail_h))
            .left_0()
            .w_full()
            .h(px(5.))
            .flex()
            .items_center()
            .cursor(CursorStyle::ResizeRow)
            .occlude()
            .child(div().h(px(1.)).w_full().bg(rgb(pal.divider())))
            .hover(|s| s.bg(rgb(pal.border)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _w, _cx| {
                    let y: f32 = ev.position.y.into();
                    *this.procs_split_drag.lock().expect("conn procs split lock") =
                        Some((y, this.procs_detail_h));
                }),
            )
            .on_drag(drag, move |_, _, _, cx| cx.new(|_| crate::sidebar::SplitterGhost))
            .on_drag_move(cx.listener(
                |this, e: &gpui::DragMoveEvent<crate::procs::ProcSplitDrag>, w, cx| {
                    this.on_procs_splitter_drag(e, w, cx);
                },
            ))
            .into_any_element()
    }

    fn on_procs_splitter_drag(
        &mut self,
        e: &gpui::DragMoveEvent<crate::procs::ProcSplitDrag>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let y: f32 = e.event.position.y.into();
        let state = e.drag(cx).0.clone();
        let mut anchor = state.lock().expect("conn procs split lock");
        if !e.event.dragging() {
            *anchor = None;
            return;
        }
        let &mut (start_y, start_h) = anchor.get_or_insert((y, self.procs_detail_h));
        let win_h: f32 = window.viewport_size().height.into();
        let h = (start_h + (start_y - y))
            .clamp(crate::procs::DETAIL_MIN_H, crate::procs::procs_detail_max_h(win_h));
        if h != self.procs_detail_h {
            self.procs_detail_h = h;
            self.db
                .set_setting(crate::procs::SETTING_PROCS_DETAIL_H, &format!("{h}"));
            cx.notify();
        }
    }

    /// 菜单浮层（目录树右键：下载/上传）。
    fn render_menu_overlay(&self, _window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        use ui_kit::base::dropdown::{self as kit_menu, MenuEntry};
        let loc = crate::i18n::current(cx);
        let tr = |k: crate::i18n::Tr| crate::i18n::tl(loc, k).to_string();
        let ic = icons::asset_path;
        let entries: Vec<MenuEntry<ConnMenuAction>> = match &menu.target {
            crate::sidebar::MenuTarget::DirFile(p) => vec![kit_menu::icon_item(
                &ic(icons::DOWNLOAD),
                &tr(crate::i18n::Tr::MenuDownload),
                ConnMenuAction::DirDownload(p.clone()),
            )],
            crate::sidebar::MenuTarget::DirDir(p) | crate::sidebar::MenuTarget::DirBlank(p) => {
                vec![kit_menu::icon_item(
                    &ic(icons::UPLOAD),
                    &tr(crate::i18n::Tr::MenuUploadHere),
                    ConnMenuAction::DirUpload(p.clone()),
                )]
            }
            // 连接窗的菜单只来自目录树；其余目标防御性忽略。
            _ => return None,
        };
        kit_menu::overlay(
            entries,
            menu.origin,
            kit_menu::MENU_W,
            theme::current(cx).kit(),
            _window,
            cx,
            |this, action, _window, cx| this.run_menu_action(action, cx),
            |this, _window, cx| {
                this.menu = None;
                cx.notify();
            },
        )
    }

    /// 上传覆盖确认 modal（与主窗同款；确认后回宿主入队）。
    fn render_overwrite_modal(&self, cx: &Context<Self>) -> Option<AnyElement> {
        use ui_kit::base::button::{self as kit_button, ButtonKind, ButtonSize};
        let c = self.confirm_overwrite.as_ref()?;
        let pal = theme::current(cx);
        let kit = pal.kit();
        let body = div()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .text_size(px(12.5))
                    .text_color(rgb(pal.muted))
                    .child(crate::i18n::tf(
                        cx,
                        crate::i18n::Tr::OverwriteConfirmBody,
                        &[&c.conflicts.to_string()],
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .justify_end()
                    .child(kit_button::button(
                        "conn-overwrite-cancel",
                        crate::i18n::t(cx, crate::i18n::Tr::Cancel),
                        ButtonKind::Secondary,
                        ButtonSize::Md,
                        true,
                        kit,
                        cx,
                        |this, _ev, _window, cx| {
                            this.confirm_overwrite = None;
                            cx.notify();
                        },
                    ))
                    .child(kit_button::button(
                        "conn-overwrite-ok",
                        crate::i18n::t(cx, crate::i18n::Tr::OverwriteConfirmOk),
                        ButtonKind::Danger,
                        ButtonSize::Md,
                        true,
                        kit,
                        cx,
                        |this, _ev, _window, cx| {
                            if let Some(c) = this.confirm_overwrite.take() {
                                let (files, dir, host_id) = (c.files, c.remote_dir, c.host_id);
                                if let Some(h) = this.ssh_host_by_id(cx, host_id) {
                                    h.update(cx, |h, cx| h.enqueue_uploads(files, &dir, cx));
                                }
                            }
                            cx.notify();
                        },
                    )),
            );
        Some(ui_kit::base::modal::overlay(
            &c.modal,
            crate::i18n::t(cx, crate::i18n::Tr::OverwriteConfirmTitle),
            360.,
            body.into_any_element(),
            kit,
            cx,
            |this, _window, cx| {
                this.confirm_overwrite = None;
                cx.notify();
            },
        ))
    }

    fn ssh_host_by_id(&self, cx: &App, id: u64) -> Option<Entity<SessionHost>> {
        match &self.host {
            Some(crate::app_ui::AnyHost::Ssh(h)) if h.read(cx).id == id => Some(h.clone()),
            _ => None,
        }
    }

    /// 顶部浮条（与主窗同款视觉）。
    fn render_notice(&self, w: f32, cx: &Context<Self>) -> Option<AnyElement> {
        let (msg, at) = self.notice.as_ref()?;
        if at.elapsed() >= std::time::Duration::from_millis(3500) {
            return None;
        }
        let pal = theme::current(cx);
        let kit = pal.kit();
        Some(
            div()
                .id("conn-notice-layer")
                .absolute()
                .top(px(38.))
                .left_0()
                .w(px(w))
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("conn-notice")
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(30.))
                        .px_4()
                        .rounded_md()
                        .bg(rgb(kit.panel))
                        .border_1()
                        .border_color(rgb(kit.border))
                        .shadow_md()
                        .text_size(px(12.))
                        .text_color(rgb(pal.text))
                        .child(crate::app_ui::svg_icon(icons::INFO, 14., pal.warn))
                        .child(div().child(msg.clone())),
                )
                .into_any_element(),
        )
    }
}

/// 连接窗菜单动作（仅目录树两入口；与主窗 MenuAction 分立，互不串窗）。
#[derive(Clone)]
enum ConnMenuAction {
    DirDownload(String),
    DirUpload(String),
}

impl Render for ConnectionWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 背景效果对账（开窗 WindowOptions 只管初值；tint 覆盖 macOS 27 材质修复）。
        let fx = theme::bg_fx(cx);
        if fx != self.applied_fx {
            self.applied_fx = fx;
            window.set_background_appearance(fx.window_appearance());
            ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        }
        let (w, h): (f32, f32) = {
            let sz = window.viewport_size();
            (sz.width.into(), sz.height.into())
        };

        let base = div()
            .id("conn-root")
            .size_full()
            .relative()
            .text_color(rgb(theme::current(cx).text))
            .text_size(px(13.))
            .font_family("System UI")
            // ⌘W = 非破坏性并回主窗口（与红绿灯关窗一致）。
            .on_action(cx.listener(|this, _: &crate::app_ui::CloseTab, window, cx| {
                this.merge_back(window, cx);
            }));

        let Some(host) = self.host.clone() else {
            return base
                .bg(theme::current(cx).surface(theme::current(cx).bg))
                .into_any_element();
        };
        // RDP 宿主：右面板与右缘工具栏整体隐藏（零占位，桌面即内容）。
        let is_ssh = matches!(host, crate::app_ui::AnyHost::Ssh(_));
        let toolbar = self.render_toolbar(&host, w, cx);
        let center = self.render_center(&host, window, cx);
        let right = if is_ssh {
            self.right_open.then(|| match &host {
                crate::app_ui::AnyHost::Ssh(ssh_host) => {
                    self.render_right(Some(ssh_host), h, cx)
                }
                crate::app_ui::AnyHost::Rdp(_) => div().into_any_element(),
            })
        } else {
            None
        };
        let right_toolbar = is_ssh.then(|| self.render_right_toolbar(h, cx));
        let overlay = self.render_menu_overlay(window, cx);
        let overwrite = self.render_overwrite_modal(cx);
        let notice = self.render_notice(w, cx);

        base.child(toolbar)
            .child(center)
            .children(right)
            .children(right_toolbar)
            .children(overlay)
            .children(overwrite)
            .children(notice)
            .into_any_element()
    }
}

/// 读取记忆的连接窗 bounds（x,y,w,h）。
pub(crate) fn remembered_bounds() -> Option<gpui::Bounds<gpui::Pixels>> {
    let v = Db::open().get_setting(SETTING_CONNWIN_BOUNDS)?;
    let parts: Vec<f32> = v.split(',').filter_map(|s| s.parse().ok()).collect();
    if parts.len() != 4 || parts.iter().any(|p| !p.is_finite()) {
        return None;
    }
    Some(gpui::Bounds {
        origin: gpui::point(gpui::px(parts[0]), gpui::px(parts[1])),
        size: gpui::size(gpui::px(parts[2]), gpui::px(parts[3])),
    })
}
