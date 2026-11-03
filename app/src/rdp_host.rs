//! RDP 宿主与桌面视图：SessionHost 的 RDP 对应物（壳 × 宿主架构的第二个宿主类型）。
//!
//! - [`RdpHost`]：三态机（Connecting/Live/Failed）+ connect_log + 连接日志/重试
//!   渲染（与 SSH 同款形态）；数据面为空（无目录/系统/进程面板——RDP 桌面即内容）。
//! - [`DesktopView`]：远程桌面渲染 + 键鼠转发。渲染走 canvas + `window.paint_image`
//!   （每帧一个单帧 `Arc<RenderImage>`，引擎已输出 BGRA；换帧经 `drop_image`
//!   释放旧纹理——gpui atlas 无自动驱逐，不 drop 会内存泄漏）。键鼠经
//!   track_focus 抢占焦点后捕获，键盘按逻辑键名映射 RDP scancode（US 布局近似，
//!   见 rdp.rs 的表），修饰键以状态差分注入（gpui 只报组合状态，不报单独按下）。

use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    prelude::*, px, rgb, App, AnyElement, AppContext, Canvas, ClickEvent, Context, Entity,
    EventEmitter, FocusHandle, IntoElement, KeyDownEvent, KeyUpEvent, Modifiers,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    Pixels, Point, Render, ScrollWheelEvent, Styled, WeakEntity, Window, div,
};
use ironrdp_input::MouseButton as RdpButton;

use crate::rdp::{
    modifier_codes, scancode_for, spawn_engine, RdpEvent, RdpFrame, RdpHandle, RdpInput,
    RdpParams, RdpStep,
};

/// RDP 宿主 → 壳事件（对齐 SessionHost 的 HostEvent::Closed 语义）。
pub(crate) enum RdpHostEvent {
    Closed { reason: String },
}

/// RDP 连接三态（镜像 TabKind）。
pub(crate) enum RdpKind {
    Connecting { params: RdpParams },
    Live {
        view: Entity<DesktopView>,
        handle: RdpHandle,
        opened_at: Instant,
        width: u16,
        height: u16,
    },
    Failed { params: RdpParams, error: String },
}

pub(crate) struct RdpHost {
    pub(crate) id: u64,
    pub(crate) title: String,
    pub(crate) icon: Option<String>,
    pub(crate) kind: RdpKind,
    /// 连接过程日志：(距发起毫秒, 阶段)。
    pub(crate) connect_log: Vec<(u32, RdpStep)>,
}

impl EventEmitter<RdpHostEvent> for RdpHost {}

impl RdpHost {
    pub(crate) fn new(
        id: u64,
        title: String,
        icon: Option<String>,
        params: RdpParams,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            id,
            title,
            icon,
            kind: RdpKind::Connecting { params },
            connect_log: Vec::new(),
        };
        this.connect(cx);
        this
    }

    /// 发起连接（重试共用入口）：拉引擎、消费事件流回填宿主状态。
    pub(crate) fn connect(&mut self, cx: &mut Context<Self>) {
        let params = match &self.kind {
            RdpKind::Connecting { params } | RdpKind::Failed { params, .. } => params.clone(),
            _ => return,
        };
        self.kind = RdpKind::Connecting { params: params.clone() };
        self.connect_log.clear();
        let started = Instant::now();
        let (handle, rx) = spawn_engine(params);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            while let Ok(ev) = rx.recv_async().await {
                let handle = handle.clone();
                let Ok(()) = this.update(cx, |h, cx| {
                    match ev {
                        RdpEvent::Step(step) => {
                            let ms = started.elapsed().as_millis() as u32;
                            h.connect_log.push((ms, step));
                            cx.notify();
                        }
                        RdpEvent::Connected { .. } => {
                            // 尺寸在 FirstFrame 时随 Live 落定。
                        }
                        RdpEvent::Frame(frame) => {
                            // 首帧 = Live 时机（视图要有一帧可画）。
                            if matches!(h.kind, RdpKind::Connecting { .. }) {
                                let (w, hh) = (frame.width, frame.height);
                                let live_handle = handle.clone();
                                let view = cx.new(|cx| {
                                    DesktopView::new(handle.clone(), w, hh, frame, cx)
                                });
                                h.kind = RdpKind::Live {
                                    view,
                                    handle: live_handle,
                                    opened_at: Instant::now(),
                                    width: w,
                                    height: hh,
                                };
                                h.connect_log.clear();
                            } else if let RdpKind::Live { view, .. } = &h.kind {
                                view.update(cx, |v, cx| v.set_frame(frame, cx));
                            }
                            cx.notify();
                        }
                        RdpEvent::Finished(res) => {
                            h.finish(
                                res.err().unwrap_or_else(|| "连接已关闭".into()),
                                cx,
                            );
                            return;
                        }
                    }
                }) else {
                    // 宿主已销毁（tab 关闭）：撤引擎。
                    handle.cancel();
                    break;
                };
            }
        })
        .detach();
    }

    /// 连接结束（远端断开/错误/手动）：转 Failed + 通知壳收尾（幂等）。
    fn finish(&mut self, reason: String, cx: &mut Context<Self>) {
        if let RdpKind::Live { handle, .. } = &self.kind {
            handle.cancel();
        }
        let params = self.params();
        self.kind = RdpKind::Failed { params, error: reason.clone() };
        cx.emit(RdpHostEvent::Closed { reason });
        cx.notify();
    }

    /// 手动断开（断开按钮）。
    pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {
        let reason = crate::i18n::t(cx, crate::i18n::Tr::ReasonManualDisconnect).to_string();
        self.finish(reason, cx);
    }

    /// 失败页重连。
    pub(crate) fn retry(&mut self, cx: &mut Context<Self>) {
        self.connect(cx);
    }

    /// 关闭宿主（tab 关闭）：撤引擎（输入通道随句柄释放）。
    pub(crate) fn shutdown(&mut self) {
        if let RdpKind::Live { handle, .. } = &self.kind {
            handle.cancel();
        }
    }

    pub(crate) fn params(&self) -> RdpParams {
        match &self.kind {
            RdpKind::Connecting { params } | RdpKind::Failed { params, .. } => params.clone(),
            RdpKind::Live { .. } => {
                // Live 后参数不可达（引擎持有）；宿主语义上不需要——去重键由
                // 壳侧快照维护。
                RdpParams {
                    host: String::new(),
                    port: 0,
                    username: String::new(),
                    password: String::new(),
                }
            }
        }
    }

    /// 状态圆点色（tab 条复用 SessionHost 同款语义）。
    pub(crate) fn state_dot(&self, pal: &crate::theme::PalFx) -> u32 {
        match &self.kind {
            RdpKind::Connecting { .. } => pal.warn,
            RdpKind::Live { .. } => pal.ok,
            RdpKind::Failed { .. } => pal.error,
        }
    }

    pub(crate) fn state_text(
        &self,
        pal: &crate::theme::PalFx,
        loc: crate::i18n::Locale,
    ) -> (u32, &'static str) {
        match &self.kind {
            RdpKind::Connecting { .. } => {
                (pal.warn, crate::i18n::tl(loc, crate::i18n::Tr::TabConnecting))
            }
            RdpKind::Live { .. } => (pal.ok, crate::i18n::tl(loc, crate::i18n::Tr::TabConnected)),
            RdpKind::Failed { .. } => {
                (pal.error, crate::i18n::tl(loc, crate::i18n::Tr::TabDisconnected))
            }
        }
    }

    /// 连接过程日志框（连接中/失败页共用；与 SSH 的 render_connect_log 同形态）。
    pub(crate) fn render_connect_log(&self, cx: &App) -> AnyElement {
        use gpui::{div, IntoElement as _, Styled as _};
        let pal = crate::theme::current(cx);
        let loc = crate::i18n::current(cx);
        if self.connect_log.is_empty() {
            return div().into_any_element();
        }
        let target = {
            let p = self.params();
            format!("{}:{}", p.host, p.port)
        };
        let t = |k: crate::i18n::Tr| crate::i18n::tl(loc, k).to_string();
        let mut lines = div().flex().flex_col().gap(px(2.));
        for (ms, step) in &self.connect_log {
            let text = match step {
                RdpStep::Tcp => crate::i18n::tlf(loc, crate::i18n::Tr::StepTcp, &[&target]),
                RdpStep::Tls => t(crate::i18n::Tr::RdpStepTls),
                RdpStep::Nla => t(crate::i18n::Tr::RdpStepNla),
                RdpStep::Session => t(crate::i18n::Tr::RdpStepSession),
                RdpStep::FirstFrame => t(crate::i18n::Tr::RdpStepFrame),
            };
            lines = lines.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(44.))
                            .flex_none()
                            .text_color(rgb(pal.dim))
                            .child(crate::theme::fmt_step_ms(*ms)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_color(rgb(if matches!(step, RdpStep::FirstFrame) {
                                pal.ok
                            } else {
                                pal.muted
                            }))
                            .child(text),
                    ),
            );
        }
        div()
            .id(gpui::SharedString::from(format!("rdp-log-{}", self.id)))
            .w(px(430.))
            .max_h(px(230.))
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
            .text_size(px(11.))
            .child(lines)
            .into_any_element()
    }
}

// ---------- DesktopView ----------

/// 视图元素在窗口中的绘制区（paint 阶段写入，输入阶段读取做坐标换算）。
type SharedRect = Arc<Mutex<Option<(Point<Pixels>, Pixels, Pixels)>>>;

pub struct DesktopView {
    handle: RdpHandle,
    focus: FocusHandle,
    /// 远程桌面尺寸（协商定值）。
    desktop_w: u16,
    desktop_h: u16,
    /// 当前帧（BGRA 已就绪的单帧 RenderImage）。
    frame: Option<Arc<gpui::RenderImage>>,
    /// 待释放的上一帧（paint 时 drop_image，防 atlas 泄漏）。
    stale: Option<Arc<gpui::RenderImage>>,
    /// 绘制区（窗口绝对坐标 + 宽高；contain 适配后的图像矩形）。
    fit: SharedRect,
    /// 修饰键当前状态（差分注入 press/release）。
    mods: Modifiers,
}

impl DesktopView {
    fn new(handle: RdpHandle, w: u16, h: u16, first: RdpFrame, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        Self {
            handle,
            focus,
            desktop_w: w,
            desktop_h: h,
            frame: Some(render_image(first)),
            stale: None,
            fit: Arc::new(Mutex::new(None)),
            mods: Modifiers::default(),
        }
    }

    fn set_frame(&mut self, f: RdpFrame, cx: &mut Context<Self>) {
        // 旧帧待释放（下一帧 paint 时 drop_image，防 atlas 泄漏）。
        self.stale = self.frame.replace(render_image(f));
        cx.notify();
    }

    /// 窗口坐标 → 远程桌面坐标（contain 适配逆变换）。
    fn to_remote(&self, p: Point<Pixels>) -> Option<(u16, u16)> {
        let (origin, w, h) = self.fit.lock().unwrap().clone()?;
        let (w, h): (f32, f32) = (w.into(), h.into());
        if w <= 0. || h <= 0. {
            return None;
        }
        let (ox, oy): (f32, f32) = (origin.x.into(), origin.y.into());
        let (px, py): (f32, f32) = (p.x.into(), p.y.into());
        let rx = (px - ox) / w * f32::from(self.desktop_w);
        let ry = (py - oy) / h * f32::from(self.desktop_h);
        if rx < 0. || ry < 0. || rx >= f32::from(self.desktop_w) || ry >= f32::from(self.desktop_h)
        {
            return None;
        }
        Some((rx as u16, ry as u16))
    }

    /// 修饰键差分 → 输入事件（gpui 报组合状态；RDP 需要单独的按下/释放）。
    fn sync_modifiers(&mut self, now: &Modifiers) {
        let pairs = [
            (now.control, self.mods.control, modifier_codes::CTRL),
            (now.shift, self.mods.shift, modifier_codes::SHIFT),
            (now.alt, self.mods.alt, modifier_codes::ALT),
            (now.platform, self.mods.platform, modifier_codes::META),
        ];
        for (cur, prev, code) in pairs {
            if cur && !prev {
                self.handle.send_input(RdpInput::KeyPressed(code));
            } else if !cur && prev {
                self.handle.send_input(RdpInput::KeyReleased(code));
            }
        }
        self.mods = *now;
    }
}

/// RDPFrame → 单帧 RenderImage（引擎输出已 BGRA，直接成帧）。
fn render_image(f: RdpFrame) -> Arc<gpui::RenderImage> {
    let buf = image::ImageBuffer::from_raw(u32::from(f.width), u32::from(f.height), f.bgra)
        .expect("帧缓冲尺寸一致");
    Arc::new(gpui::RenderImage::new(smallvec::SmallVec::from_elem(
        image::Frame::new(buf),
        1,
    )))
}

/// contain 适配矩形（返回窗口坐标下的绘制原点与宽高）。
fn contain_fit(
    bounds: gpui::Bounds<Pixels>,
    dw: u16,
    dh: u16,
) -> (Point<Pixels>, Pixels, Pixels) {
    let (bw, bh): (f32, f32) = (bounds.size.width.into(), bounds.size.height.into());
    let (dw, dh) = (f32::from(dw), f32::from(dh));
    if dw <= 0. || dh <= 0. || bw <= 0. || bh <= 0. {
        return (bounds.origin, bounds.size.width, bounds.size.height);
    }
    let scale = (bw / dw).min(bh / dh);
    let (w, h) = (dw * scale, dh * scale);
    let bx: f32 = bounds.origin.x.into();
    let by: f32 = bounds.origin.y.into();
    let (x, y) = (bx + (bw - w) / 2., by + (bh - h) / 2.);
    (Point::new(px(x), px(y)), px(w), px(h))
}

impl Render for DesktopView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let pal = crate::theme::current(cx);
        let frame = self.frame.clone();
        let stale = self.stale.take();
        let fit_store = self.fit.clone();
        let (dw, dh) = (self.desktop_w, self.desktop_h);

        let canvas = gpui::canvas(
            move |bounds: gpui::Bounds<Pixels>, _window: &mut Window, _cx: &mut App| {
                let fit = contain_fit(bounds, dw, dh);
                *fit_store.lock().unwrap() = Some(fit);
                fit
            },
            move |_bounds: gpui::Bounds<Pixels>,
                  fit: (Point<Pixels>, Pixels, Pixels),
                  window: &mut Window,
                  _cx: &mut App| {
                let (origin, w, h) = fit;
                // 旧帧纹理释放（atlas 无自动驱逐）。
                if let Some(old) = stale {
                    let _ = window.drop_image(old);
                }
                if let Some(f) = &frame {
                    let rect = gpui::Bounds {
                        origin,
                        size: gpui::size(w, h),
                    };
                    window
                        .paint_image(rect, Default::default(), f.clone(), 0, false)
                        .ok();
                }
            },
        )
        .size_full();

        // 输入捕获容器（与 gpui-terminal 同款模式：track_focus + 点击抢焦点）。
        div()
            .id("rdp-desktop")
            .size_full()
            .bg(pal.surface(pal.bg))
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus);
                    if let Some((x, y)) = this.to_remote(ev.position) {
                        this.handle.send_input(RdpInput::MouseMove { x, y });
                        this.handle.send_input(RdpInput::MousePressed(RdpButton::Left));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus);
                    if let Some((x, y)) = this.to_remote(ev.position) {
                        this.handle.send_input(RdpInput::MouseMove { x, y });
                        this.handle.send_input(RdpInput::MousePressed(RdpButton::Right));
                    }
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus);
                    if let Some((x, y)) = this.to_remote(ev.position) {
                        this.handle.send_input(RdpInput::MouseMove { x, y });
                        this.handle.send_input(RdpInput::MousePressed(RdpButton::Middle));
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _ev: &MouseUpEvent, _w, _cx| {
                    this.handle.send_input(RdpInput::MouseReleased(RdpButton::Left));
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(move |this, _ev: &MouseUpEvent, _w, _cx| {
                    this.handle.send_input(RdpInput::MouseReleased(RdpButton::Right));
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, _ev: &MouseUpEvent, _w, _cx| {
                    this.handle.send_input(RdpInput::MouseReleased(RdpButton::Middle));
                }),
            )
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _w, _cx| {
                if let Some((x, y)) = this.to_remote(ev.position) {
                    this.handle.send_input(RdpInput::MouseMove { x, y });
                }
            }))
            .on_scroll_wheel(cx.listener(move |this, ev: &ScrollWheelEvent, _w, _cx| {
                let (vertical, units) = match ev.delta {
                    gpui::ScrollDelta::Lines(v) => (true, (v.y * 120.) as i16),
                    gpui::ScrollDelta::Pixels(v) => (true, (f32::from(v.y) / 3.) as i16),
                };
                this.handle
                    .send_input(RdpInput::Wheel { vertical, units });
            }))
            .on_key_down(cx.listener(move |this, ev: &KeyDownEvent, _w, _cx| {
                // 修饰键差分先行，再发本键。
                this.sync_modifiers(&ev.keystroke.modifiers);
                if let Some(code) = scancode_for(&ev.keystroke.key) {
                    if !ev.is_held {
                        this.handle.send_input(RdpInput::KeyPressed(code));
                    }
                }
            }))
            .on_key_up(cx.listener(move |this, ev: &KeyUpEvent, _w, _cx| {
                this.sync_modifiers(&ev.keystroke.modifiers);
                if let Some(code) = scancode_for(&ev.keystroke.key) {
                    this.handle.send_input(RdpInput::KeyReleased(code));
                }
            }))
            .on_modifiers_changed(
                cx.listener(move |this, ev: &ModifiersChangedEvent, _w, _cx| {
                    this.sync_modifiers(&ev.modifiers);
                    // 锁键同步（CapsLock 状态变化）。
                    this.handle.send_input(RdpInput::Sync {
                        caps: ev.capslock.on,
                        num: false,
                    });
                }),
            )
            .child(canvas)
    }
}

impl std::fmt::Debug for RdpKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RdpKind::Connecting { .. } => write!(f, "Connecting"),
            RdpKind::Live { .. } => write!(f, "Live"),
            RdpKind::Failed { .. } => write!(f, "Failed"),
        }
    }
}
