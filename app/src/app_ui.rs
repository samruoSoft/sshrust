//! AppUi：三栏布局 + 紧凑标题栏（tab 与交通灯同排）+ 多会话 Tab + 右缘全高工具栏。
//!
//! 布局：
//! ┌──────────────────────────────────────────────┬────┐
//! │ 🚦🚦🚦 [tab1][tab2]      空白(拖拽)            │ ◧  │
//! ├──────────┬────────────────────────┬──────────┤ ◨  │ ← 右缘全高
//! │ 服务器列表 │   中间：Tab 内容(终端)   │ 文件传输 │    │   工具栏(常驻)
//! │ (可收缩)  │   连接表单 / 终端 / 错误  │ (可收缩) │    │
//! └──────────┴────────────────────────┴──────────┴────┘
//! 新增连接不走 tab 条「＋」（已移除）：入口在左侧树（右键菜单/底部工具栏）与 ⌘T。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    actions, px, rgb, AnyElement, App, AppContext, Bounds, ClickEvent, Context, CursorStyle,
    Entity, IntoElement, MouseButton, MouseDownEvent, ParentElement, Render, SharedString,
    Styled, Subscription, TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div,
    prelude::*,
};

use gpui_terminal::{TerminalConfig, TerminalView};

use sshrust_core::{mock, AuthMethod, ConnectParams, Transport};

use crate::db::{CommandData, Db, NewNode, NodeKind, ROOT_SERVERS, ServerData};
use crate::host::{HostEvent, Interest, SessionHost, TabKind};
use crate::icons;
use ui_kit::pro::scroll_area::{self, ScrollArea};
use crate::sidebar::{build_forest, SelectKey, KIT_GROUP_COMMANDS, KIT_GROUP_SERVERS, KIT_GROUP_SERVER_CMDS};
use ui_kit::pro::tree::TreeState;
use ui_kit::base::button::{self as kit_button, ButtonKind, ButtonSize};
use crate::theme::*;
use crate::theme;

actions!(
    app_ui,
    [
        NewTab, CloseTab, NextTab, PrevTab, ToggleLeft, ToggleRight, ShowAbout, ShowSettings
    ]
);

/// 原生菜单栏（macOS NSMenu，经 `App::set_menus` 注册）。
/// 首个菜单 = 应用菜单：关于 / 设置（⌘,）/ 退出（⌘Q，快捷键显示由 keymap 匹配）。
/// 语言切换时由 I18nGlobal 观察者按新 locale 重建。
pub(crate) fn app_menus(loc: crate::i18n::Locale) -> Vec<gpui::Menu> {
    let t = |k: crate::i18n::Tr| crate::i18n::tl(loc, k);
    vec![gpui::Menu {
        name: "SSHRust".into(),
        items: vec![
            gpui::MenuItem::action(t(crate::i18n::Tr::MenuAbout), ShowAbout),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action(t(crate::i18n::Tr::MenuSettings), ShowSettings),
            gpui::MenuItem::separator(),
            // Quit 定义于 main.rs（crate 根），全局监听 cx.quit()。
            gpui::MenuItem::action(t(crate::i18n::Tr::MenuQuit), crate::Quit),
        ],
    }]
}

/// 右面板宽度拖拽标记。gpui 的 on_drag_move 按标记类型过滤，
/// 与侧栏的 WidthDrag 分立，两条宽度拖拽才不会互相触发。
#[derive(Clone)]
struct RightWidthDrag(Arc<Mutex<Option<(f32, f32)>>>);

/// 右面板当前页（右缘工具栏的工具按钮选择；点击激活中的工具 = 收起面板）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RightPage {
    /// 目录浏览（目录树整页；会话状态区已迁至文件传输页）。
    Dir,
    /// 系统信息（系统/CPU/内存/网络/磁盘）。**默认页**。
    SysInfo,
    /// 安全（fail2ban 防护统计 / 登录风险与记录 / sshd 与防火墙配置）。
    Security,
    /// 进程列表（全量进程，表头排序，CPU% 双拍差分）。
    Processes,
    /// 会话状态（按 tab 列连接状态/流量/时长）。
    Sessions,
}

pub struct AppUi {
    /// 连接宿主（每 tab 一个 Entity；弹出成独立窗口时移出本表——同一时刻
    /// 一个宿主只被一个窗口渲染，见 host.rs 模块注释）。
    pub(crate) tabs: Vec<AnyHost>,
    pub(crate) active_id: u64,
    next_tab_id: u64,
    /// tab 最近使用序（最新在前）：关闭激活 tab 时回跳到最近使用的剩余 tab。
    tab_mru: Vec<u64>,
    /// tab 条横向滚动偏移（px，0 = 最左；溢出时经 ‹ › 按钮移动）。
    pub(crate) tab_scroll_x: f32,
    /// 上次渲染算出的滚动上限（内容宽 − 视口宽；箭头点击钳制用）。
    pub(crate) tab_scroll_max: f32,
    /// 上次已滚入视野的激活 tab id：只在变化时定位（否则每帧重绘都会把
    /// 用户手动滚开的位置拽回激活 tab——状态面板 1s 心跳就会触发）。
    tab_scroll_focus: u64,
    /// 已弹出为独立窗口的宿主（登记窗口句柄/实体/连接参数；关窗时收回）。
    pub(crate) popped: HashMap<u64, crate::conn_window::ConnWin>,
    /// 本窗承载的宿主链接（数据变化重绘 + 宿主事件处理）；宿主进出 tabs
    /// 时增删，Subscription drop 即退订。
    host_links: HashMap<u64, HostLink>,

    /// 侧栏树 + 界面状态持久化（SQLite）。
    pub(crate) db: Db,
    /// 侧栏树组件（kit Tree；展开/选中/重命名/拖拽内聚，事件订阅分发）。
    pub(crate) tree: Entity<TreeState>,
    /// 侧栏当前选中项（树 Select 事件的镜像，▶ 连接等入口用）。
    pub(crate) selected: Option<SelectKey>,
    /// 快捷栏高度（分割线拖拽调整，持久化）。
    pub(crate) shortcut_h: f32,
    /// 分割线拖拽锚点（鼠标 y、起始高度；每次拖拽开始时重置）。
    pub(crate) split_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 打开中的右键/下拉菜单浮层。
    pub(crate) menu: Option<crate::sidebar::ContextMenu>,
    /// 终端滚动状态（虚拟滚动模式；同屏只显示一个终端）。
    pub(crate) term_scroll_state: Entity<scroll_area::ScrollAreaState>,
    /// 会话状态页滚动状态（真实滚动模式）。
    pub(crate) sessions_scroll: Entity<scroll_area::ScrollAreaState>,
    /// 上传覆盖确认模态（目标目录已有同名文件；壳持有，确认后回宿主入队）。
    pub(crate) confirm_overwrite: Option<crate::transfer::ConfirmOverwrite>,
    /// 进程页详情区高度（分割线拖拽调整，持久化 procs.detail.h）。
    pub(crate) procs_detail_h: f32,
    /// 进程页分割线拖拽锚点（鼠标 y、起始详情高）。
    pub(crate) procs_split_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 外部搜索引擎（进程详情搜索；设置「通用 › 系统」选择，持久化）。
    pub(crate) search_engine: crate::procs::SearchEngine,
    /// 右面板当前页（见 [`RightPage`]）。
    pub(crate) right_page: RightPage,
    /// 目录页传输区高度（分割线拖拽调整，持久化）。
    pub(crate) dir_transfer_h: f32,
    /// 目录页分割线拖拽锚点（鼠标 y、起始传输区高度）。
    pub(crate) dir_split_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 侧栏宽度（右缘可拖拽调整，持久化）。
    pub(crate) sidebar_w: f32,
    /// 服务器树行模式：true = 详细两行（别名+徽章 / 地址），false = 简单单行。
    pub(crate) tree_detail: bool,
    /// 侧栏宽度拖拽锚点（鼠标 x、起始宽度）。
    pub(crate) width_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 右侧状态面板宽度（左缘可拖拽调整，持久化）。
    pub(crate) right_w: f32,
    /// 右侧面板宽度拖拽锚点（鼠标 x、起始宽度）。
    pub(crate) right_width_drag: Arc<Mutex<Option<(f32, f32)>>>,
    /// 当前主题索引（theme::THEMES），持久化于 settings。
    pub(crate) theme_idx: usize,
    /// 当前终端配色索引（theme::TERM_THEMES，独立目录）。
    /// 界面主题系列翻转时联动切换；深/浅各自记忆（terminal.theme.dark/.light）。
    pub(crate) term_theme_idx: usize,
        /// 本地着色模板：当前生效规则集（来源与编辑在设置窗 settings_view 中管理）。
    pub(crate) term_style: gpui_terminal::StyleTemplate,
    /// 终端字体（全局设置，不随模板）：家族 + 字号（设置窗「外观→控制台」）。
    pub(crate) term_font_family: String,
    pub(crate) term_font_size: f32,

    pub(crate) left_open: bool,
    pub(crate) right_open: bool,
    /// 内置 mock 服务器（懒启动，多会话复用同一实例；保活）。
    pub(crate) mock: Option<mock::MockServer>,

    /// 服务器表单对话框窗口（DialogWindow；同时一个，再开时复用并激活）。
    pub(crate) form_win: Option<ui_kit::pro::dialog::DialogHandle<crate::form_service_edit::ServiceEditForm>>,
    /// 命令表单对话框窗口（新增/编辑命令；同时一个，再开时复用并激活）。
    pub(crate) cmd_form_win:
        Option<ui_kit::pro::dialog::DialogHandle<crate::form_command_edit::CommandEditForm, crate::form_command_edit::CommandFormEvent>>,
    /// 目录名称表单对话框窗口（同时一个，再开时复用并激活）。
    pub(crate) folder_form_win:
        Option<ui_kit::pro::dialog::DialogHandle<crate::form_folder_edit::FolderEditForm, crate::form_folder_edit::FolderFormEvent>>,
    /// 「关于」对话框窗口（同时一个，再开时复用并激活）。
    pub(crate) about_win: Option<ui_kit::pro::dialog::DialogHandle<crate::about::AboutView>>,
    /// 主窗口自身句柄（表单窗口里发起连接后把主窗带到前台）。
    pub(crate) main_window: Option<gpui::WindowHandle<AppUi>>,
    /// 删除确认模态（替代原生 window.prompt）。
    pub(crate) confirm_delete: Option<ConfirmDelete>,
    /// 顶部浮条提示（运行命令无终端等；超时自动消失）。
    pub(crate) notice: Option<(String, Instant)>,
    /// 专用命令组当前对应的 server 节点（换服务器时组自动展开一次）。
    server_cmds_prev: Option<i64>,
    /// 已解析语言（树/菜单等无 cx 构建路径的取词依据；随语言切换更新）。
    pub(crate) loc: crate::i18n::Locale,
    /// 表面效果缓存（BgGlobal+ThemeGlobal 镜像；theme() 无 cx 取色用）。
    bg_params: theme::SurfaceFx,
    /// 已应用到主窗口的背景效果（render 对账，变化时调 set_background_appearance）。
    applied_fx: theme::BgFx,
    /// 已应用的模糊 tint（深/亮系；render 对账。取反哨兵初始化，首帧强制应用一次）。
    applied_tint: bool,
}

/// 删除确认模态的状态（句柄 + 目标节点）。
pub(crate) struct ConfirmDelete {
    pub modal: ui_kit::base::modal::ModalHandle,
    pub id: i64,
    pub name: String,
}

/// 主窗口对单个宿主的链接（observe = 数据变化重绘；subscribe = 宿主事件）。
/// 持有 Subscription 保活；随宿主进出 tabs 增删（drop 即退订）。
pub(crate) struct HostLink {
    /// Subscription 仅作保活句柄（drop 即退订），不读。
    #[allow(dead_code)]
    observe: Subscription,
    #[allow(dead_code)]
    events: Subscription,
}

/// 任意协议的连接宿主（壳 × 宿主架构的统一 tab 载体）。
#[derive(Clone)]
pub(crate) enum AnyHost {
    Ssh(Entity<SessionHost>),
    Rdp(Entity<crate::rdp_host::RdpHost>),
}

impl AnyHost {
    pub fn id(&self, cx: &App) -> u64 {
        match self {
            AnyHost::Ssh(h) => h.read(cx).id,
            AnyHost::Rdp(h) => h.read(cx).id,
        }
    }
    pub fn title(&self, cx: &App) -> String {
        match self {
            AnyHost::Ssh(h) => h.read(cx).title.clone(),
            AnyHost::Rdp(h) => h.read(cx).title.clone(),
        }
    }
    pub fn icon(&self, cx: &App) -> Option<String> {
        match self {
            AnyHost::Ssh(h) => h.read(cx).icon.clone(),
            AnyHost::Rdp(h) => h.read(cx).icon.clone(),
        }
    }
    pub fn state_dot(&self, pal: &theme::PalFx, cx: &App) -> u32 {
        match self {
            AnyHost::Ssh(h) => h.read(cx).state_dot(pal),
            AnyHost::Rdp(h) => h.read(cx).state_dot(pal),
        }
    }
    pub fn is_live(&self, cx: &App) -> bool {
        match self {
            AnyHost::Ssh(h) => matches!(h.read(cx).kind, TabKind::Live { .. }),
            AnyHost::Rdp(h) => matches!(h.read(cx).kind, crate::rdp_host::RdpKind::Live { .. }),
        }
    }
    /// 会话状态页/状态栏文本。
    pub fn state_text(&self, pal: &theme::PalFx, loc: crate::i18n::Locale, cx: &App) -> (u32, &'static str) {
        match self {
            AnyHost::Ssh(h) => h.read(cx).state_text(pal, loc),
            AnyHost::Rdp(h) => h.read(cx).state_text(pal, loc),
        }
    }
}

/// tab 宿主类型标记（侧栏菜单分派用）。
pub(crate) enum AnyHostKind {
    Ssh,
    Rdp,
}

/// 连接目标（入口层按协议分派）。
pub(crate) enum ConnectTarget {
    Ssh(ConnectParams),
    Rdp(crate::rdp::RdpParams),
}

/// 去重键。
pub(crate) fn conn_key_ssh(p: &ConnectParams) -> (crate::db::Protocol, String, u16) {
    (crate::db::Protocol::Ssh, p.host.clone(), p.port)
}
pub(crate) fn conn_key_rdp(p: &crate::rdp::RdpParams) -> (crate::db::Protocol, String, u16) {
    (crate::db::Protocol::Rdp, p.host.clone(), p.port)
}

impl AppUi {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let mut db = Db::open();
        // relay/令牌全局化：旧版按服务器存的值迁入全局设置（一次性）。
        crate::db::migrate_iroh_to_global(&mut db);
        let theme_idx: usize = db
            .get_setting("theme")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0)
            .min(theme::THEMES.len() - 1);
        // 界面语言：设置值（缺省 auto）→ 解析（auto 检测系统语言）。
        let loc = crate::i18n::resolve(crate::i18n::Lang::parse(
            &db.get_setting(crate::i18n::KEY_LANG).unwrap_or_default(),
        ));
        // 终端配色独立于界面主题：取界面系列对应记忆值，无记忆用系列默认。
        let series = theme::ui_series(theme_idx);
        let term_theme_idx: usize = db
            .get_setting(series.setting_key())
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&i| theme::term_for(i).series == series)
            .unwrap_or_else(|| theme::term_default(series));
        // 本地着色模板（设置窗管理：内置/用户自定义）
        let term_style = crate::settings_view::load_style(&db);
        // 终端字体（全局，不随模板）
        let term_font_family = db.get_setting("terminal.font.family").unwrap_or_else(|| "Menlo".into());
        let term_font_size = crate::settings_view::normalize_font_size(
            db.get_setting("terminal.font.size").and_then(|v| v.parse::<f32>().ok()),
        );
        let bg_fx = theme::BgFx::load(&db);
        let sidebar_w = db
            .get_setting("sidebar.width")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(LEFT_W)
            .clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
        let right_w = db
            .get_setting("right.width")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(RIGHT_W)
            .clamp(RIGHT_MIN_W, RIGHT_MAX_W);
        let shortcut_h = db
            .get_setting("sidebar.shortcut_h")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(SHORTCUT_DEFAULT_H)
            .max(SHORTCUT_MIN_H);
        let dir_transfer_h = db
            .get_setting(crate::dir_panel::SETTING_DIR_TRANSFER_H)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(crate::dir_panel::TRANSFER_DEFAULT_H)
            .max(crate::dir_panel::TRANSFER_MIN_H);
        // 持久化展开集 → kit 树 id（分组哨兵映射）
        let expanded_kit: Vec<usize> = db
            .get_setting("sidebar.expanded")
            .and_then(|v| serde_json::from_str::<Vec<i64>>(&v).ok())
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| match *id {
                        ROOT_SERVERS => Some(KIT_GROUP_SERVERS),
                        crate::db::ROOT_COMMANDS => Some(KIT_GROUP_COMMANDS),
                        crate::db::ROOT_SERVER_CMDS => Some(KIT_GROUP_SERVER_CMDS),
                        n if n > 0 => Some(n as usize),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_else(|| {
                vec![KIT_GROUP_SERVERS, KIT_GROUP_COMMANDS, KIT_GROUP_SERVER_CMDS]
            });

        // 树组件：事件订阅分发（选中/双击连接/展开持久化/右键菜单/重命名/拖拽）
        let tree = cx.new(|cx| TreeState::new(cx));
        cx.subscribe(&tree, |this, _, ev, cx| this.on_tree_event(ev, cx)).detach();
        tree.update(cx, |t, cx| t.set_expanded(expanded_kit, cx));
        // 树行模式（简洁/详细，持久化；缺省详细）。
        let tree_detail = db
            .get_setting("sidebar.tree.detail")
            .map(|v| v != "0")
            .unwrap_or(true);
        tree.update(cx, |t, cx| t.set_detail(tree_detail, cx));

        // 终端滚动状态（虚拟滚动模式；同屏只显示一个终端；owner 2 避开 1 tree）。
        let term_scroll_state = cx.new(|_| scroll_area::ScrollAreaState::new(2));
        // 会话状态页滚动（真实滚动模式；owner 4）。
        let sessions_scroll = cx.new(|_| scroll_area::ScrollAreaState::new(4));
        cx.observe(&term_scroll_state, |_, _, cx| cx.notify()).detach();
        cx.observe(&sessions_scroll, |_, _, cx| cx.notify()).detach();
        // 进程页详情区高度（分割线拖拽，持久化）。
        let procs_detail_h = db
            .get_setting(crate::procs::SETTING_PROCS_DETAIL_H)
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(crate::procs::DETAIL_DEFAULT_H)
            .max(crate::procs::DETAIL_MIN_H);
        // 外部搜索引擎（进程详情搜索，持久化）。
        let search_engine = crate::procs::SearchEngine::parse(
            &db.get_setting(crate::procs::SETTING_SEARCH_ENGINE).unwrap_or_default(),
        );

        let this = Self {
            tabs: Vec::new(),
            active_id: 0,
            next_tab_id: 1,
            tab_mru: Vec::new(),
            tab_scroll_x: 0.,
            tab_scroll_max: 0.,
            tab_scroll_focus: 0,
            popped: HashMap::new(),
            host_links: HashMap::new(),
            db,
            tree,
            selected: None,
            shortcut_h,
            split_drag: Arc::new(Mutex::new(None)),
            menu: None,
            term_scroll_state,
            sessions_scroll,
            confirm_overwrite: None,
            procs_detail_h,
            procs_split_drag: Arc::new(Mutex::new(None)),
            search_engine,
            right_page: RightPage::SysInfo,
            dir_transfer_h,
            dir_split_drag: Arc::new(Mutex::new(None)),
            sidebar_w,
            tree_detail,
            width_drag: Arc::new(Mutex::new(None)),
            right_w,
            right_width_drag: Arc::new(Mutex::new(None)),
            form_win: None,
            cmd_form_win: None,
            folder_form_win: None,
            about_win: None,
            main_window: None,
            notice: None,
            server_cmds_prev: None,
            theme_idx,
            term_theme_idx,
            term_style,
            term_font_family,
            term_font_size,
            left_open: true,
            right_open: true,
            mock: None,
            confirm_delete: None,
            loc,
            bg_params: bg_fx.fx(theme::ui_series(theme_idx) == theme::TermSeries::Light),
            applied_fx: bg_fx,
            applied_tint: theme::ui_series(theme_idx) != theme::TermSeries::Dark,
        };
        // 初始：空状态（不预建「新建连接」tab）；⌘T / ＋ / 双击服务器随时新建。
        cx.set_global(theme::ThemeGlobal(theme_idx));
        // 背景透明度全局镜像：各窗口（含弹出窗/对话框）render 时读取对账。
        cx.set_global(theme::BgGlobal(bg_fx));
        cx.observe_global::<theme::BgGlobal>(|this, cx| {
            this.bg_params = theme::surface_fx(cx);
            // 已连接终端的默认背景 alpha 在 colors 里，必须推新配置
            // （新建连接走 terminal_config 自动带上，这里管存量）。
            this.refresh_term_theme(cx);
            cx.notify();
        })
        .detach();
        // 主题系列翻转同样改变有效不透明度（亮色系保可读档）：刷新表面 alpha
        // 与已连接终端的背景 alpha（TermPalette 的 alpha 经 refresh_term_theme 推入）。
        // 树组件是独立 Entity、渲染用的是缓存注入的 kit Theme，切主题必须
        // 重建推新——否则侧栏/宿主目录树文字停留在旧系列（亮色系下仍是黑系的
        // 浅色字）。宿主目录树随宿主走，逐个重建。
        cx.observe_global::<theme::ThemeGlobal>(|this, cx| {
            this.bg_params = theme::surface_fx(cx);
            this.refresh_term_theme(cx);
            this.refresh_tree(cx);
            for h in this.tabs.clone() {
                if let AnyHost::Ssh(h) = h {
                    h.update(cx, |h, cx| h.refresh_dir_tree(cx));
                }
            }
            cx.notify();
        })
        .detach();
        // 语言全局镜像 + 观察自身：设置窗切语言 set_global 后本窗（及本实体的
        // 渲染路径）即时更新树/菜单文案。
        cx.set_global(crate::i18n::I18nGlobal(loc));
        cx.observe_global::<crate::i18n::I18nGlobal>(|this, cx| {
            this.loc = crate::i18n::current(cx);
            // 原生菜单栏文案随语言即时重建（set_menus 幂等重建 NSMenu）。
            cx.set_menus(app_menus(this.loc));
            this.refresh_tree(cx);
            cx.notify();
        })
        .detach();
        let mut ui = this;
        ui.refresh_tree(cx);
        // 会话状态页的 1s 刷新（面板数据驱动的重绘由各宿主自己的 ticker 负责）。
        ui.spawn_status_ticker(cx);
        ui
    }

    // ---------- 宿主查询/链接（壳 ↔ 宿主桥） ----------

    /// 当前激活宿主（克隆；无 tab = None）。
    pub(crate) fn active_host(&self, cx: &App) -> Option<AnyHost> {
        self.tabs.iter().find(|h| h.id(cx) == self.active_id).cloned()
    }

    /// 按 id 找 SSH 宿主（覆盖确认回执等 SSH 数据面定位）。
    pub(crate) fn host_by_id(&self, cx: &App, id: u64) -> Option<Entity<SessionHost>> {
        if let Some(AnyHost::Ssh(h)) = self.tabs.iter().find(|h| h.id(cx) == id) {
            return Some(h.clone());
        }
        match self.popped.get(&id).map(|pw| &pw.host) {
            Some(AnyHost::Ssh(h)) => Some(h.clone()),
            _ => None,
        }
    }

    /// 宿主进入本窗 tabs 时挂链接（数据变化重绘 + 宿主事件）；重复调用幂等。
    fn link_host(&mut self, host: &AnyHost, cx: &mut Context<Self>) {
        let id = host.id(cx);
        if self.host_links.contains_key(&id) {
            return;
        }
        let (observe, events) = match host {
            AnyHost::Ssh(h) => {
                let o = cx.observe(h, |_, _, cx| cx.notify());
                let e = cx.subscribe(h, |this, h, ev: &HostEvent, cx| {
                    this.on_host_event(h.clone(), ev, cx)
                });
                (o, e)
            }
            AnyHost::Rdp(h) => {
                let o = cx.observe(h, |_, _, cx| cx.notify());
                let e = cx.subscribe(h, |this, h, ev: &crate::rdp_host::RdpHostEvent, cx| {
                    this.on_rdp_host_event(h.clone(), ev, cx)
                });
                (o, e)
            }
        };
        self.host_links.insert(id, HostLink { observe, events });
    }

    /// RDP 宿主事件（对齐 SSH Closed 收尾语义）。
    fn on_rdp_host_event(
        &mut self,
        host: Entity<crate::rdp_host::RdpHost>,
        ev: &crate::rdp_host::RdpHostEvent,
        cx: &mut Context<Self>,
    ) {
        match ev {
            crate::rdp_host::RdpHostEvent::Live => {
                // 首帧已到：刷新侧栏在线圆点（开窗时那次刷新还是「连接中」态）。
                self.refresh_tree(cx);
            }
            crate::rdp_host::RdpHostEvent::Closed { reason } => {
                self.refresh_tree(cx);
                let id = host.read(cx).id;
                if let Some(pw) = self.popped.get(&id).cloned() {
                    let _ = pw.entity.update(cx, |s, _| s.closed = Some(reason.clone()));
                    let _ = pw.window.update(cx, |_, window, _| window.remove_window());
                }
            }
        }
    }

    /// 宿主离开本窗 tabs（弹出/关闭）时摘链接。
    fn unlink_host(&mut self, id: u64) {
        self.host_links.remove(&id);
    }

    /// 宿主事件处理（菜单浮层/覆盖确认/浮条/断开收尾——壳的职责）。
    /// 壳位事件（DirMenu/ConfirmOverwrite/Notice）只在宿主位于本窗 tabs 时处理
    /// （弹出窗的宿主由其窗口自己照看；阶段 2 连接窗订阅同一事件流）；
    /// Closed 无论宿主在哪都要处理。
    fn on_host_event(&mut self, host: Entity<SessionHost>, ev: &HostEvent, cx: &mut Context<Self>) {
        let host_id = host.read(cx).id;
        let in_tabs = self.tabs.iter().any(|h| h.id(cx) == host_id);
        match ev {
            HostEvent::DirMenu { id, position } if in_tabs => {
                // 树节点 → 远端路径：文件=下载入口，目录/空白=上传到该目录。
                let target = match id.and_then(|id| host.read(cx).dir_paths.get(&id).cloned()) {
                    Some((path, true)) => crate::sidebar::MenuTarget::DirDir(path),
                    Some((path, false)) => crate::sidebar::MenuTarget::DirFile(path),
                    None => match host.read(cx).dir.cwd.clone() {
                        Some(cwd) => crate::sidebar::MenuTarget::DirBlank(cwd),
                        None => return,
                    },
                };
                self.open_menu(target, *position, cx);
            }
            HostEvent::ConfirmOverwrite { files, remote_dir, conflicts } if in_tabs => {
                self.confirm_overwrite = Some(crate::transfer::ConfirmOverwrite {
                    modal: ui_kit::base::modal::ModalHandle::new(cx),
                    files: files.clone(),
                    remote_dir: remote_dir.clone(),
                    conflicts: *conflicts,
                    host_id,
                });
                cx.notify();
            }
            HostEvent::Notice(msg) if in_tabs => {
                self.show_notice(msg.clone(), cx);
            }
            HostEvent::Live => {
                // 宿主已转 Live：主窗刷新侧栏圆点/专用命令组。连接发起时的那次
                // 刷新还是「连接中」态（专用命令组为空），不补这一次树就一直是
                // 旧数据——专用命令点不开，直到「新增」等操作顺带刷新。
                self.refresh_tree(cx);
            }
            HostEvent::Closed { reason } => {
                // 宿主已转 Failed：主窗刷新侧栏圆点/专用命令组；若宿主在弹出
                // 窗口中，记录原因并关其窗（on_window_closed 随即收回成 Failed tab）。
                self.refresh_tree(cx);
                if let Some(pw) = self.popped.get(&host_id).cloned() {
                    let _ = pw.entity.update(cx, |s, _| s.closed = Some(reason.clone()));
                    let _ = pw.window.update(cx, |_, window, _| window.remove_window());
                }
            }
            _ => {}
        }
    }

    /// 当前主窗面板状态 → 激活宿主的 interest（探针零流量闸门）。
    fn interest_now(&self) -> Interest {
        Interest {
            dir: self.right_open && self.right_page == RightPage::Dir,
            sys: self.right_open && self.right_page == RightPage::SysInfo,
            procs: self.right_open && self.right_page == RightPage::Processes,
            security: self.right_open && self.right_page == RightPage::Security,
        }
    }

    /// 把当前面板状态推给激活宿主（切 tab / 面板开合 / 换页时调用；RDP 无数据面）。
    fn sync_interest(&mut self, cx: &mut Context<Self>) {
        let i = self.interest_now();
        if let Some(AnyHost::Ssh(h)) = self.active_host(cx) {
            h.update(cx, |h, cx| h.set_interest(i, cx));
        }
    }

    /// 当前激活 Live tab 对应的 db 服务器节点（专用命令组的数据源）。
    /// 表单直连/mock 等未落库的主机返回 None（专用组不显示）。
    pub(crate) fn active_server_node(&self, cx: &App) -> Option<(i64, String)> {
        let host = self.active_host(cx)?;
        let AnyHost::Ssh(host) = host else { return None };
        let h = host.read(cx);
        let TabKind::Live { session, .. } = &h.kind else { return None };
        let node = self.db.server_by_addr(&session.params.host, session.params.port)?;
        let title = if node.name.trim().is_empty() {
            match &node.kind {
                NodeKind::Server(d) => d.host.clone(),
                _ => node.name.clone(),
            }
        } else {
            node.name.clone()
        };
        Some((node.id, title))
    }

    /// 由 db + 连接态重建树数据并推入组件（任何节点/在线态变更后调用）。
    pub(crate) fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let server_cmds = self.active_server_node(cx);
        let forest = build_forest(
            &self.db,
            &self.theme(),
            &|h, p| self.host_is_live(cx, h, p),
            self.loc,
            server_cmds.clone(),
        );
        let kit = self.theme().kit();
        // 从未连接到有连接：专用命令组获得内容时自动展开一次
        // （组本身常驻，用户手动收起后换服务器不再强制展开）。
        let server_appeared =
            server_cmds.is_some() && self.server_cmds_prev.is_none();
        self.server_cmds_prev = server_cmds.as_ref().map(|(sid, _)| *sid);
        self.tree.update(cx, |t, cx| {
            t.set_theme(kit, cx);
            if server_appeared {
                t.expand(KIT_GROUP_SERVER_CMDS, cx);
            }
            t.set_nodes(forest, cx);
        });
    }

    /// 顶部浮条提示（约 3.5 秒后自动消失）。
    pub(crate) fn show_notice(&mut self, msg: String, cx: &mut Context<Self>) {
        self.notice = Some((msg, Instant::now()));
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui::AsyncApp| {
            cx.background_executor().timer(std::time::Duration::from_millis(3500)).await;
            let _ = this.update(cx, |ui, cx| {
                // 只清除未被后续提示覆盖的那一条。
                if ui.notice.as_ref().is_some_and(|(_, at)| at.elapsed() >= std::time::Duration::from_millis(3400)) {
                    ui.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---------- Tab 管理 ----------

    // ---------- 服务器表单（独立窗口） ----------

    /// 打开新增/编辑服务器表单窗口（已开则复用载入并激活）。
    /// error：打开时预设的错误提示（缺口令连接时引导输入）。
    pub(crate) fn open_server_form(
        &mut self,
        parent: i64,
        load: crate::form_service_edit::FormLoad,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let handle = match self.form_win.take() {
            Some(h) if h.is_open(cx) => h,
            _ => {
                let main = cx.entity().downgrade();
                let entity =
                    cx.new(|cx| crate::form_service_edit::ServiceEditForm::new(parent, load.clone(), main, cx));
                let spec = ui_kit::pro::dialog::DialogSpec {
                    title: crate::i18n::t(
                        cx,
                        if load.is_some() {
                            crate::i18n::Tr::EditServerTitle
                        } else {
                            crate::i18n::Tr::NewServerTitle
                        },
                    )
                    .to_string(),
                    width: 480.,
                    height: 500.,
                    min_width: 440.,
                    min_height: 400.,
                    surface_alpha: Some(theme::surface_fx(cx).alpha),
                    surface_blur: theme::bg_fx(cx).blur,
                    ..Default::default()
                };
                // 弹出窗主题跟随 app 当前主题（非硬编码深色）。
                ui_kit::pro::dialog::open_dialog_themed(
                    entity,
                    spec,
                    crate::theme::current(cx).kit(),
                    cx,
                )
            }
        };
        // 开窗建立的模糊视图需要按当前主题系列 tint（复用已开窗时幂等无害）。
        ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        // 复用已开窗口重载内容；新开时重载等值无副作用。
        handle.content(cx).update(cx, |f, cx| f.load_for(parent, load, cx));
        handle.activate(cx);
        if let Some(msg) = error {
            handle.content(cx).update(cx, |f, cx| f.preset_error(msg, cx));
        }
        self.form_win = Some(handle);
    }

    /// 表单保存落库（编辑就地更新，新增插到目标父目录；树中选中作落点反馈）。
    pub(crate) fn persist_server_form(
        &mut self,
        out: crate::form_service_edit::ServerFormOutput,
        cx: &mut Context<Self>,
    ) {
        let icon = out.icon.clone();
        // relay/令牌已迁全局设置（db::iroh_global）；ServerData 的旧字段仅作兼容保留。
        // 编辑时保留机器配置摘要（树行徽章的探针缓存）：地址未变仍是同一台机器；
        // 地址变了旧摘要作废，清空待下次登录探针回写。曾无条件清空——保存后
        // 徽章消失，且在连着的会话里下一次探针即触发摘要回写。
        let spec = out
            .editing
            .and_then(|id| self.db.node(id))
            .and_then(|n| match &n.kind {
                NodeKind::Server(d) if d.host == out.host && d.port == out.port => {
                    Some(d.spec.clone())
                }
                _ => None,
            })
            .unwrap_or_default();
        let data = ServerData {
            host: out.host,
            port: out.port,
            username: out.username,
            auth: out.auth,
            mode: out.mode,
            iroh_relay: String::new(),
            iroh_token: String::new(),
            spec,
            protocol: out.protocol,
        };
        let node_id = match out.editing {
            Some(id) => {
                self.db.update_node(id, &out.name, NodeKind::Server(data));
                id
            }
            None => self
                .db
                .insert(NewNode {
                    parent: out.parent,
                    name: out.name,
                    kind: NodeKind::Server(data),
                })
                .id,
        };
        // 图标显式落库（None = 清回按名称自动匹配）。
        self.db.set_node_icon(node_id, icon.as_deref().unwrap_or(""));
        self.selected = Some(SelectKey::Node(node_id));
        self.refresh_tree(cx);
        cx.notify();
    }

    /// 主窗口带到前台（表单窗口里发起连接后调用）。
    pub(crate) fn activate_main_window(&mut self, cx: &mut Context<Self>) {
        if let Some(wh) = self.main_window.clone() {
            let _ = wh.update(cx, |_, window, _| window.activate_window());
        }
    }

    // ---------- 命令表单（独立窗口） ----------

    /// 打开新增/编辑命令表单窗口（已开则复用载入并激活）。
    /// footer：保存（校验 → 回本窗落库）+ 取消（关窗即放弃）。
    pub(crate) fn open_command_form(
        &mut self,
        parent: i64,
        load: crate::form_command_edit::CmdFormLoad,
        cx: &mut Context<Self>,
    ) {
        let handle = match self.cmd_form_win.take() {
            Some(h) if h.is_open(cx) => h,
            _ => {
                let main = cx.entity().downgrade();
                let entity =
                    cx.new(|cx| crate::form_command_edit::CommandEditForm::new(parent, load.clone(), main, cx));
                let spec = ui_kit::pro::dialog::DialogSpec {
                    title: crate::i18n::t(
                        cx,
                        if load.is_some() {
                            crate::i18n::Tr::EditCommandTitle
                        } else {
                            crate::i18n::Tr::NewCommandTitle
                        },
                    )
                    .to_string(),
                    width: 480.,
                    height: 460.,
                    min_width: 420.,
                    min_height: 340.,
                    surface_alpha: Some(theme::surface_fx(cx).alpha),
                    surface_blur: theme::bg_fx(cx).blur,
                    ..Default::default()
                };
                // 底部工具栏：取消 | 弹性空隙 | 保存（需求定式：保存/取消）。
                let footer = ui_kit::pro::dialog::DialogFooter::new(
                    move |p: &Entity<crate::form_command_edit::CommandEditForm>,
                          closer: &ui_kit::pro::dialog::DialogCloser<
                          crate::form_command_edit::CommandEditForm,
                          crate::form_command_edit::CommandFormEvent,
                      >,
                          cx: &gpui::App| {
                        let kit = crate::theme::current(cx).kit();
                        let cancel_closer = closer.clone();
                        div()
                            .flex()
                            .gap_3()
                            .w_full()
                            .child(kit_button::button_for(
                                "cmd-form-cancel",
                                crate::i18n::t(cx, crate::i18n::Tr::Cancel),
                                ButtonKind::Secondary,
                                ButtonSize::Md,
                                true,
                                kit,
                                p.clone(),
                                move |_p, _e, _w, cx| cancel_closer.close(cx),
                            ))
                            .child(div().flex_1())
                            .child(kit_button::button_for(
                                "cmd-form-save",
                                crate::i18n::t(cx, crate::i18n::Tr::BtnSave),
                                ButtonKind::Primary,
                                ButtonSize::Md,
                                true,
                                kit,
                                p.clone(),
                                move |p, _e, _w, cx| p.save(cx),
                            ))
                            .into_any_element()
                    },
                );
                // 保存成功（Saved 事件）→ 关窗。
                ui_kit::pro::dialog::open_dialog_ex(
                    entity,
                    spec,
                    Some(footer),
                    crate::theme::current(cx).kit(),
                    Some(std::rc::Rc::new(
                        |_ev: &crate::form_command_edit::CommandFormEvent,
                          closer: &ui_kit::pro::dialog::DialogCloser<
                          crate::form_command_edit::CommandEditForm,
                          crate::form_command_edit::CommandFormEvent,
                      >,
                          cx: &mut gpui::App| {
                            closer.close(cx);
                        },
                    )),
                    cx,
                )
            }
        };
        // 开窗建立的模糊视图需要按当前主题系列 tint（复用已开窗时幂等无害）。
        ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        // 复用已开窗口重载内容；新开时重载等值无副作用。
        handle.content(cx).update(cx, |f, cx| f.load_for(parent, load, cx));
        handle.activate(cx);
        self.cmd_form_win = Some(handle);
    }

    /// 命令表单保存落库（编辑就地更新，新增插到目标父目录；树中选中作落点反馈）。
    pub(crate) fn persist_command_form(
        &mut self,
        out: crate::form_command_edit::CommandFormOutput,
        cx: &mut Context<Self>,
    ) {
        let data = CommandData {
            command: out.command,
            description: out.description,
        };
        let node_id = match out.editing {
            Some(id) => {
                self.db.update_node(id, &out.title, NodeKind::Command(data));
                id
            }
            None => self
                .db
                .insert(NewNode {
                    parent: out.parent,
                    name: out.title,
                    kind: NodeKind::Command(data),
                })
                .id,
        };
        self.selected = Some(SelectKey::Node(node_id));
        self.refresh_tree(cx);
        cx.notify();
    }

    // ---------- 目录名称表单（独立窗口） ----------

    /// 打开目录编辑表单窗口（单字段名称 + footer 保存/取消；已开则复用载入）。
    pub(crate) fn open_folder_form(&mut self, id: i64, name: String, cx: &mut Context<Self>) {
        let handle = match self.folder_form_win.take() {
            Some(h) if h.is_open(cx) => h,
            _ => {
                let main = cx.entity().downgrade();
                let entity =
                    cx.new(|cx| crate::form_folder_edit::FolderEditForm::new(id, name.clone(), main, cx));
                let spec = ui_kit::pro::dialog::DialogSpec {
                    title: crate::i18n::t(cx, crate::i18n::Tr::EditFolderTitle).to_string(),
                    width: 380.,
                    height: 190.,
                    min_width: 320.,
                    min_height: 160.,
                    surface_alpha: Some(theme::surface_fx(cx).alpha),
                    surface_blur: theme::bg_fx(cx).blur,
                    ..Default::default()
                };
                let footer = ui_kit::pro::dialog::DialogFooter::new(
                    move |p: &Entity<crate::form_folder_edit::FolderEditForm>,
                          closer: &ui_kit::pro::dialog::DialogCloser<
                          crate::form_folder_edit::FolderEditForm,
                          crate::form_folder_edit::FolderFormEvent,
                      >,
                          cx: &gpui::App| {
                        let kit = crate::theme::current(cx).kit();
                        let cancel_closer = closer.clone();
                        div()
                            .flex()
                            .gap_3()
                            .w_full()
                            .child(kit_button::button_for(
                                "folder-form-cancel",
                                crate::i18n::t(cx, crate::i18n::Tr::Cancel),
                                ButtonKind::Secondary,
                                ButtonSize::Md,
                                true,
                                kit,
                                p.clone(),
                                move |_p, _e, _w, cx| cancel_closer.close(cx),
                            ))
                            .child(div().flex_1())
                            .child(kit_button::button_for(
                                "folder-form-save",
                                crate::i18n::t(cx, crate::i18n::Tr::BtnSave),
                                ButtonKind::Primary,
                                ButtonSize::Md,
                                true,
                                kit,
                                p.clone(),
                                move |p, _e, _w, cx| p.save(cx),
                            ))
                            .into_any_element()
                    },
                );
                ui_kit::pro::dialog::open_dialog_ex(
                    entity,
                    spec,
                    Some(footer),
                    crate::theme::current(cx).kit(),
                    Some(std::rc::Rc::new(
                        |_ev: &crate::form_folder_edit::FolderFormEvent,
                          closer: &ui_kit::pro::dialog::DialogCloser<
                          crate::form_folder_edit::FolderEditForm,
                          crate::form_folder_edit::FolderFormEvent,
                      >,
                          cx: &mut gpui::App| {
                            closer.close(cx);
                        },
                    )),
                    cx,
                )
            }
        };
        // 开窗建立的模糊视图需要按当前主题系列 tint（复用已开窗时幂等无害）。
        ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        handle.content(cx).update(cx, |f, cx| f.load_for(id, name, cx));
        handle.activate(cx);
        self.folder_form_win = Some(handle);
    }

    /// 目录表单保存落库（就地改名，不动 parent/sort/icon）。
    pub(crate) fn persist_folder_form(
        &mut self,
        out: crate::form_folder_edit::FolderFormOutput,
        cx: &mut Context<Self>,
    ) {
        self.db.rename(out.id, &out.name);
        self.selected = Some(SelectKey::Node(out.id));
        self.refresh_tree(cx);
        cx.notify();
    }

    /// 运行命令到控制台：写入当前激活 Live tab 的 PTY（active 优先，
    /// 其次主窗口任一 Live tab / 弹出窗口的 Live tab，并前置对应窗口）。
    pub(crate) fn run_command_node(&mut self, id: i64, cx: &mut Context<Self>) {        let Some(node) = self.db.node(id) else { return };
        let NodeKind::Command(data) = &node.kind else { return };
        let cmd = data.command.trim().to_string();
        if cmd.is_empty() {
            let msg = crate::i18n::t(cx, crate::i18n::Tr::NoticeCmdEmpty).to_string();
            self.show_notice(msg, cx);
            return;
        }
        use std::io::Write as _;
        // 目标终端三级回退：激活 Live → 主窗口首个 Live → 弹出窗口首个 Live。
        // RDP 宿主无 PTY，跳过。
        let live_ssh = |h: &AnyHost, cx: &App| match h {
            AnyHost::Ssh(h) => {
                matches!(h.read(cx).kind, TabKind::Live { .. }).then(|| h.clone())
            }
            AnyHost::Rdp(_) => None,
        };
        let mut target = self
            .tabs
            .iter()
            .find(|h| h.id(cx) == self.active_id)
            .and_then(|h| live_ssh(h, cx));
        if target.is_none() {
            target = self.tabs.iter().find_map(|h| live_ssh(h, cx));
        }
        if let Some(host) = target {
            let session = match &host.read(cx).kind {
                TabKind::Live { session, .. } => session.clone(),
                _ => unreachable!(),
            };
            let _ = session.writer().write_all(format!("{cmd}\n").as_bytes());
            // 切到该 tab（用户视角 = 命令落在正看着的终端里）。
            self.active_id = host.read(cx).id;
            self.sync_interest(cx);
            self.refresh_tree(cx);
            cx.notify();
            return;
        }
        // 弹出独立窗口的终端：取第一个仍在线的 SSH，前置其窗口后写入。
        for pw in self.popped.values() {
            if let AnyHost::Ssh(h) = &pw.host {
                if let TabKind::Live { session, .. } = &h.read(cx).kind {
                    let _ = session.writer().write_all(format!("{cmd}\n").as_bytes());
                    let _ = pw.window.update(cx, |_, window, _| window.activate_window());
                    return;
                }
            }
        }
        let msg = crate::i18n::t(cx, crate::i18n::Tr::NoticeNoConsole).to_string();
        self.show_notice(msg, cx);
    }

    pub(crate) fn open_connecting_tab(
        &mut self,
        title: String,
        params: ConnectParams,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // 去重：该主机已有连接中/已连接的会话（主窗 tab 或连接窗）则直接跳转，
        // 避免重复开会话。
        if self.activate_existing(&conn_key_ssh(&params), cx) {
            return;
        }
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let main = cx.entity().downgrade();
        let host = cx.new(|cx| {
            SessionHost::new(
                tab_id,
                title,
                icon,
                TabKind::Connecting { params },
                main,
                cx,
            )
        });
        let any = AnyHost::Ssh(host.clone());
        self.tabs.push(any.clone());
        self.link_host(&any, cx);
        self.activate_tab(tab_id, cx);
        self.refresh_tree(cx);
        host.update(cx, |h, cx| h.connect(cx));
    }

    /// RDP 入口（表单「连接」/服务器树）：建 RdpHost 宿主进主窗 tab。
    pub(crate) fn open_connecting_rdp(
        &mut self,
        title: String,
        params: crate::rdp::RdpParams,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.activate_existing(&conn_key_rdp(&params), cx) {
            return;
        }
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let host = cx.new(|cx| crate::rdp_host::RdpHost::new(tab_id, title, icon, params, cx));
        let any = AnyHost::Rdp(host);
        self.tabs.push(any.clone());
        self.link_host(&any, cx);
        self.activate_tab(tab_id, cx);
        self.refresh_tree(cx);
        cx.notify();
    }

    /// 同目标去重：已有连接中/已连接的会话则跳转（主窗 tab 激活 / 连接窗前置），
    /// 返回 true = 已处理，调用方不再新建。键 = (协议, host, port)。
    pub(crate) fn activate_existing(
        &mut self,
        key: &(crate::db::Protocol, String, u16),
        cx: &mut Context<Self>,
    ) -> bool {
        // 主窗 tabs：激活对应 tab。
        if let Some(existing) = self.tabs.iter().find(|h| {
            let live_or_connecting = match h {
                AnyHost::Ssh(h) => matches!(
                    h.read(cx).kind,
                    TabKind::Live { .. } | TabKind::Connecting { .. }
                ),
                AnyHost::Rdp(h) => matches!(
                    h.read(cx).kind,
                    crate::rdp_host::RdpKind::Live { .. }
                        | crate::rdp_host::RdpKind::Connecting { .. }
                ),
            };
            live_or_connecting && self.host_conn_key(h, cx) == Some(key.clone())
        }) {
            self.activate_tab(existing.id(cx), cx);
            self.refresh_tree(cx);
            return true;
        }
        // 连接窗：前置对应窗口。
        for pw in self.popped.values() {
            if &pw.key == key {
                let _ = pw.window.update(cx, |_, window, _| window.activate_window());
                return true;
            }
        }
        false
    }

    /// 宿主连接键（Live 态的 SSH 参数不可得——由 tab 建立时的键快照兜底，
    /// 见 AnyHostTab 登记处；此处返回 None 的宿主不参与去重匹配）。
    fn host_conn_key(&self, h: &AnyHost, cx: &App) -> Option<(crate::db::Protocol, String, u16)> {
        match h {
            AnyHost::Ssh(h) => {
                let hh = h.read(cx);
                let p = hh.params();
                Some((crate::db::Protocol::Ssh, p.host, p.port))
            }
            AnyHost::Rdp(h) => {
                let p = h.read(cx).params();
                Some((crate::db::Protocol::Rdp, p.host, p.port))
            }
        }
    }

    /// 「在独立窗口中连接」：建宿主后直接开连接窗（不经主窗 tab；
    /// Connecting 态在窗内展示，成功即 Live，失败可窗内重试或并回主窗）。
    pub(crate) fn open_connecting_window(
        &mut self,
        title: String,
        params: ConnectParams,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.activate_existing(&conn_key_ssh(&params), cx) {
            return;
        }
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let main = cx.entity().downgrade();
        let host = cx.new(|cx| {
            SessionHost::new(
                tab_id,
                title,
                icon,
                TabKind::Connecting { params },
                main,
                cx,
            )
        });
        // 事件链接照挂（Closed 收尾由主窗统一照看，见 on_host_event）。
        let any = AnyHost::Ssh(host.clone());
        self.link_host(&any, cx);
        self.open_conn_window(any, cx);
        host.update(cx, |h, cx| h.connect(cx));
        self.refresh_tree(cx);
        cx.notify();
    }

    /// RDP「在独立窗口中连接」：建宿主后直接开连接窗（桌面即内容）。
    pub(crate) fn open_connecting_rdp_window(
        &mut self,
        title: String,
        params: crate::rdp::RdpParams,
        icon: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.activate_existing(&conn_key_rdp(&params), cx) {
            return;
        }
        let tab_id = self.next_tab_id;
        self.next_tab_id += 1;
        let host = cx.new(|cx| crate::rdp_host::RdpHost::new(tab_id, title, icon, params, cx));
        let any = AnyHost::Rdp(host);
        self.link_host(&any, cx);
        self.open_conn_window(any, cx);
        self.refresh_tree(cx);
        cx.notify();
    }

    /// 打开承载宿主的连接窗并登记（弹出/直连共用；移动语义：宿主不在主窗 tabs）。
    fn open_conn_window(&mut self, host: AnyHost, cx: &mut Context<Self>) {
        let id = host.id(cx);
        let key = self.host_conn_key(&host, cx).expect("宿主必带连接键");
        let title: SharedString = host.title(cx).into();
        // 位置记忆：上次连接窗的位置/尺寸（并入主窗时落盘）；无记忆居中默认。
        let bounds = crate::conn_window::remembered_bounds()
            .unwrap_or_else(|| Bounds::centered(None, gpui::size(px(1000.), px(640.)), cx));
        let bg_appearance = theme::bg_fx(cx).window_appearance();
        let main = cx.entity().downgrade();
        let entity = cx.new(|cx| {
            crate::conn_window::ConnectionWindow::new(
                host.clone(),
                main,
                1_000_000 + id as usize,
                cx,
            )
        });
        let handle = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(gpui::Size {
                        width: px(560.),
                        height: px(380.),
                    }),
                    titlebar: Some(TitlebarOptions {
                        title: Some(title),
                        appears_transparent: false,
                        traffic_light_position: None,
                    }),
                    window_background: bg_appearance,
                    ..Default::default()
                },
                |_window, _cx| entity.clone(),
            )
            .expect("open connection window");
        // 开窗建立的模糊视图需要按当前主题系列 tint（幂等，全局枚举）。
        ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        self.popped.insert(
            id,
            crate::conn_window::ConnWin { window: handle, entity, host, key },
        );
        cx.notify();
    }

    /// 终端配置：Menlo 默认字体 + 终端配色模板（独立于界面主题）+ 本地着色模板 + 四边 4px 内边距。
    pub(crate) fn terminal_config(&self, cx: &gpui::App) -> TerminalConfig {
        TerminalConfig {
            font_family: self.term_font_family.clone(),
            font_size: px(self.term_font_size),
            padding: gpui::Edges::all(px(4.0)),
            colors: {
                let fx = theme::surface_fx(cx);
                crate::theme::term_for(self.term_theme_idx)
                    .to_gpui_with_frost(fx.alpha, fx.dim, fx.lift)
            },
            style: self.term_style.clone(),
            ..Default::default()
        }
    }

    /// 配色/着色模板/字体变化后，把新外观推入所有已打开的 Live 终端。
    pub(crate) fn refresh_term_theme(&mut self, cx: &mut Context<Self>) {
        let colors = {
            let fx = theme::surface_fx(cx);
            crate::theme::term_for(self.term_theme_idx).to_gpui_with_frost(fx.alpha, fx.dim, fx.lift)
        };
        let style = self.term_style.clone();
        let family = self.term_font_family.clone();
        let size = px(self.term_font_size);
        // 收集主窗口与弹出独立窗口的全部 Live 终端（弹出窗的终端实体随宿主
        // 移动，不推进去的话切主题/透明度时它们保持旧外观）。
        let mut terms: Vec<Entity<TerminalView>> = Vec::new();
        for host in &self.tabs {
            if let AnyHost::Ssh(h) = host {
                if let TabKind::Live { term, .. } = &h.read(cx).kind {
                    terms.push(term.clone());
                }
            }
        }
        for pw in self.popped.values() {
            if let AnyHost::Ssh(h) = &pw.host {
                if let TabKind::Live { term, .. } = &h.read(cx).kind {
                    terms.push(term.clone());
                }
            }
        }
        for term in terms {
            term.update(cx, |t, cx| {
                let mut cfg = t.config().clone();
                cfg.colors = colors.clone();
                cfg.style = style.clone();
                cfg.font_family = family.clone();
                cfg.font_size = size;
                t.update_config(cfg, cx);
            });
        }
    }

    /// 设置窗外观变更事件：从 DB 重载配色/着色模板/字体并推入已开终端。
    pub(crate) fn reload_terminal_appearance(&mut self, cx: &mut Context<Self>) {
        let series = theme::ui_series(self.theme_idx);
        if let Some(idx) = self
            .db
            .get_setting(series.setting_key())
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&i| theme::term_for(i).series == series)
        {
            self.term_theme_idx = idx;
        }
        self.term_style = crate::settings_view::load_style(&self.db);
        if let Some(f) = self.db.get_setting("terminal.font.family") {
            if !f.is_empty() {
                self.term_font_family = f;
            }
        }
        self.term_font_size = crate::settings_view::normalize_font_size(
            self.db.get_setting("terminal.font.size").and_then(|v| v.parse::<f32>().ok()),
        );
        self.refresh_term_theme(cx);
        cx.notify();
    }

    /// 打开 app 设置弹出窗（终端配色 + 着色模板；后续设置项在此扩展）。
    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        crate::settings_view::open_settings(&cx.entity(), cx);
    }

    /// 打开「关于」对话框（固定尺寸；已开时复用并带到前台）。
    pub(crate) fn open_about(&mut self, cx: &mut Context<Self>) {
        if let Some(h) = self.about_win.take() {
            if h.is_open(cx) {
                h.activate(cx);
                self.about_win = Some(h);
                return;
            }
        }
        let view = cx.new(|cx| crate::about::AboutView::new(cx));
        let spec = ui_kit::pro::dialog::DialogSpec {
            title: crate::i18n::t(cx, crate::i18n::Tr::MenuAbout).to_string(),
            width: 360.,
            height: 300.,
            min_width: 360.,
            min_height: 300.,
            resizable: false,
            surface_alpha: Some(theme::surface_fx(cx).alpha),
            surface_blur: theme::bg_fx(cx).blur,
            ..Default::default()
        };
        let handle =
            ui_kit::pro::dialog::open_dialog_themed(view, spec, theme::current(cx).kit(), cx);
        // 开窗建立的模糊视图需要按当前主题系列 tint（幂等）。
        ui_kit::platform::set_blur_tint(!theme::is_light(cx));
        self.about_win = Some(handle);
    }

    /// 切换界面主题。系列（深/浅）翻转时终端配色联动到该系列记忆值；
    /// 系列内切换不动终端配色——两套配置独立、仅黑白系列同步。
    pub(crate) fn set_ui_theme(&mut self, idx: usize, cx: &mut Context<Self>) {
        self.theme_idx = idx.min(theme::THEMES.len() - 1);
        self.db.set_setting("theme", &format!("{}", self.theme_idx));
        let series = theme::ui_series(self.theme_idx);
        if theme::term_for(self.term_theme_idx).series != series {
            self.term_theme_idx = self
                .db
                .get_setting(series.setting_key())
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&i| theme::term_for(i).series == series)
                .unwrap_or_else(|| theme::term_default(series));
            // 终端配色/背景 alpha 刷新由下方 set_global(ThemeGlobal) 的观察者统一执行。
        }
        cx.set_global(theme::ThemeGlobal(self.theme_idx));
        self.refresh_tree(cx);
        cx.notify();
    }

    /// 把 Live 宿主弹出为独立连接窗（移动语义：主窗口 tab 移除，关窗时送回）。
    pub(crate) fn pop_out_tab(&mut self, id: u64, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|h| h.id(cx) == id) else { return };
        // 仅 SSH 宿主可弹出（RDP 见 pop_out_rdp）。
        let AnyHost::Ssh(ssh_host) = self.tabs[idx].clone() else { return };
        if !matches!(ssh_host.read(cx).kind, TabKind::Live { .. }) {
            return;
        }
        let host = AnyHost::Ssh(ssh_host.clone());
        self.tabs.remove(idx);
        // 离开本窗：清 interest（面板数据面探针停发，零流量）。事件链接保留
        //（断开收尾仍需主窗照看：Closed → 关连接窗 → on_window_closed 收回）。
        ssh_host.update(cx, |h, cx| h.set_interest(Interest::default(), cx));
        if self.active_id == id {
            // 弹出的是激活 tab：回最近使用的剩余 tab（无记录回第一个）。
            let next = self
                .tab_mru
                .iter()
                .find(|&&x| x != id && self.tabs.iter().any(|h| h.id(cx) == x))
                .copied()
                .or_else(|| self.tabs.first().map(|h| h.id(cx)));
            if let Some(n) = next {
                self.activate_tab(n, cx);
            } else {
                self.active_id = 0;
            }
        }
        self.tab_mru.retain(|&x| x != id);
        self.open_conn_window(host, cx);
        self.refresh_tree(cx);
    }

    /// 把 RDP 宿主弹到独立连接窗（Live 态；画面即内容，右面板隐藏）。
    pub(crate) fn pop_out_rdp(&mut self, id: u64, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|h| h.id(cx) == id) else { return };
        let AnyHost::Rdp(rdp_host) = self.tabs[idx].clone() else { return };
        if !matches!(rdp_host.read(cx).kind, crate::rdp_host::RdpKind::Live { .. }) {
            return;
        }
        let host = self.tabs.remove(idx);
        if self.active_id == id {
            let next = self
                .tab_mru
                .iter()
                .find(|&&x| x != id && self.tabs.iter().any(|h| h.id(cx) == x))
                .copied()
                .or_else(|| self.tabs.first().map(|h| h.id(cx)));
            if let Some(n) = next {
                self.activate_tab(n, cx);
            } else {
                self.active_id = 0;
            }
        }
        self.tab_mru.retain(|&x| x != id);
        self.open_conn_window(host, cx);
        self.refresh_tree(cx);
    }

    /// 独立窗口的宿主送回主窗口（并入主窗口 / 关窗回调统一入口）。
    /// `closed` = 会话已断开的转 Failed 材料（原因文案）。
    pub(crate) fn reaccept_host(
        &mut self,
        host: AnyHost,
        closed: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let id = host.id(cx);
        if let (Some(reason), AnyHost::Ssh(h)) = (&closed, &host) {
            h.update(cx, |h, cx| {
                // 仅 Live 才需要转 Failed（断开事件可能已自行转好）。
                if matches!(h.kind, TabKind::Live { .. }) {
                    let params = h.params();
                    h.kind = TabKind::Failed { params, error: reason.clone() };
                }
                cx.notify();
            });
        }
        self.popped.remove(&id);
        self.tabs.push(host.clone());
        self.link_host(&host, cx);
        self.active_id = id;
        self.refresh_tree(cx);
        // SSH 宿主：面板 interest 同步；RDP 无数据面。
        if let AnyHost::Ssh(h) = &host {
            let _ = h;
            self.sync_interest(cx);
        }
        cx.notify();
    }

    /// 独立窗口被关闭（红绿灯等）后收回其中的宿主。
    /// 由 main 的 on_window_closed 回调驱动；merge_back 路径已先摘除登记，不会重复。
    pub(crate) fn reattach_dead_windows(&mut self, cx: &mut Context<Self>) {
        let dead: Vec<u64> = self
            .popped
            .iter()
            .filter(|(_, pw)| pw.window.update(cx, |_, _, _| ()).is_err())
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            if let Some(pw) = self.popped.remove(&id) {
                let (host, closed) =
                    pw.entity.update(cx, |s, _| (s.host.take(), s.closed.take()));
                if let Some(host) = host {
                    self.reaccept_host(host, closed, cx);
                }
            }
        }
    }

    pub fn close_active_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab_by_id(self.active_id, cx);
    }

    fn close_tab_by_id(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self.tabs.iter().position(|h| h.id(cx) == id) {
            // 关会话 + 撤销在途传输；宿主移出 tabs 后随最后句柄释放，
            // 其探针/轮询任务（弱引用）随之自停。
            let host = self.tabs.remove(pos);
            match &host {
                AnyHost::Ssh(h) => h.update(cx, |h, _| h.shutdown()),
                AnyHost::Rdp(h) => h.update(cx, |h, _| h.shutdown()),
            }
            self.unlink_host(id);
            if self.tabs.is_empty() {
                // 允许空：中间显示空态提示
                cx.notify();
            } else if self.active_id == id {
                // 回最近使用的剩余 tab（无记录回邻近位）。
                let next = self
                    .tab_mru
                    .iter()
                    .find(|&&x| x != id && self.tabs.iter().any(|h| h.id(cx) == x))
                    .copied()
                    .unwrap_or_else(|| self.tabs[pos.min(self.tabs.len() - 1)].id(cx));
                self.activate_tab(next, cx);
            }
            self.tab_mru.retain(|&x| x != id);
            // 在线圆点 / 专用命令组随连接消失。
            self.refresh_tree(cx);
            cx.notify();
        }
    }

    /// ⌘T：打开新增服务器表单窗口（表单已从 tab 迁到独立窗口）。
    pub fn new_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.open_server_form(ROOT_SERVERS, None, None, cx);
    }

    fn cycle_tab(&mut self, dir: i32, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let pos = self
            .tabs
            .iter()
            .position(|h| h.id(cx) == self.active_id)
            .unwrap_or(0);
        let next = (pos as i32 + dir).rem_euclid(self.tabs.len() as i32) as usize;
        self.activate_tab(self.tabs[next].id(cx), cx);
        self.refresh_tree(cx);
        cx.notify();
    }

    pub fn toggle_left(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.left_open = !self.left_open;
        cx.notify();
    }

    pub fn toggle_right(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.right_open = !self.right_open;
        // 面板状态变化 → 激活宿主 interest 同步（展开即取数，收起即零流量）。
        self.sync_interest(cx);
        cx.notify();
    }

    /// 工具按钮选择右面板页：点激活中的工具 = 收起面板；点其它 = 切页并展开。
    /// 切到对应页立即取数（经宿主 interest 闸门），不等 ticker / 后续交互。
    pub(crate) fn select_right_page(&mut self, page: RightPage, cx: &mut Context<Self>) {
        if self.right_open && self.right_page == page {
            self.right_open = false;
        } else {
            self.right_open = true;
            self.right_page = page;
        }
        self.sync_interest(cx);
        cx.notify();
    }

    fn spawn_status_ticker(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this: WeakEntity<AppUi>, cx: &mut gpui::AsyncApp| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let Ok(()) = this.update(cx, |ui, cx| {
                    // 会话状态页（按 tab 列状态/流量/时长）需要 1s 心跳重绘；
                    // 各连接面板数据的探针与差分由各宿主自己的 ticker 负责。
                    if ui.right_open && ui.right_page == RightPage::Sessions {
                        cx.notify();
                    }
                }) else {
                    break;
                };
            }
        })
        .detach();
    }

    // ---------- 连接入口 ----------

    pub fn connect_mock(&mut self, cx: &mut Context<Self>) {
        // mock 服务器懒启动，多 tab 复用。
        if let Some(server) = &self.mock {
            self.open_connecting_tab("mock".into(), mock_params(server.port), Some("server".into()), cx);
            return;
        }
        cx.spawn(async move |this: WeakEntity<AppUi>, cx: &mut gpui::AsyncApp| {
            let spawned = super::RUNTIME
                .get()
                .expect("tokio runtime")
                .spawn(mock::spawn())
                .await
                .expect("join mock spawn");
            let _ = this.update(cx, |ui: &mut AppUi, cx: &mut Context<AppUi>| match spawned {
                Ok(server) => {
                    ui.open_connecting_tab(
                        "mock".into(),
                        mock_params(server.port),
                        Some("server".into()),
                        cx,
                    );
                    ui.mock = Some(server);
                }
                Err(e) => {
                    // mock 失败只打日志（表单已是独立窗口，无处回显）。
                    let _ = (ui, cx);
                    eprintln!("mock 启动失败: {e}");
                }
            });
        })
        .detach();
    }

    /// 当前配色（含表面透明度）：`pal.x` 直读，表面色经 `pal.surface(pal.bg)`。
    pub(crate) fn theme(&self) -> theme::PalFx {
        theme::PalFx::build(
            &theme::THEMES[self.theme_idx.min(theme::THEMES.len() - 1)].1,
            self.bg_params,
        )
    }

    /// 中间区可用宽度：窗口宽 − 侧栏 − 右面板 − 右缘工具栏（收起的面板计 0）。
    /// render/render_center/render_form 三处共用，保证扣减口径一致。
    pub(crate) fn center_w(&self, win_w: f32) -> f32 {
        self.center_w_impl(win_w, false)
    }

    /// RDP 激活时右面板不渲染也不占宽（见 render_right 的隐藏分支）。
    pub(crate) fn center_w_rdp(&self, win_w: f32) -> f32 {
        self.center_w_impl(win_w, true)
    }

    fn center_w_impl(&self, win_w: f32, rdp_active: bool) -> f32 {
        let sb = if self.left_open { self.sidebar_w } else { 0.0 };
        let rp = if self.right_open && !rdp_active { self.right_w } else { 0.0 };
        (win_w - sb - rp - RIGHT_TOOLBAR_W).max(0.)
    }

    // ---------- 渲染 ----------

    /// 顶部居中浮条提示（show_notice 触发；超时自动消失，纯展示不拦截交互）。
    fn render_notice(&self, win_w: f32) -> Option<AnyElement> {
        let (msg, at) = self.notice.as_ref()?;
        if at.elapsed() >= std::time::Duration::from_millis(3500) {
            return None;
        }
        let pal = self.theme();
        let kit = pal.kit();
        Some(
            div()
                .id("app-notice-layer")
                .absolute()
                .top(px(TITLEBAR_H + 8.))
                .left_0()
                .w(px(win_w))
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("app-notice")
                        .flex()
                        .items_center()
                        .gap_2()
                        .h(px(30.))
                        .px_4()
                        .rounded_md()
                        // 浮层不吃整窗模糊：底色不透明。
                        .bg(rgb(kit.panel))
                        .border_1()
                        .border_color(rgb(kit.border))
                        .shadow_md()
                        .text_size(px(12.))
                        .text_color(rgb(pal.text))
                        .child(svg_icon(icons::INFO, 14., pal.warn))
                        .child(div().child(msg.clone())),
                )
                .into_any_element(),
        )
    }

    /// 删除确认模态（kit Modal）：取消/Esc/点遮罩关闭，删除执行 perform_delete。
    fn render_confirm_modal(&self, cx: &Context<Self>) -> Option<AnyElement> {        let c = self.confirm_delete.as_ref()?;
        let kit = self.theme().kit();
        let body = div()
            .flex()
            .flex_col()
            .gap_5()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(rgb(self.theme().muted))
                            .child(crate::i18n::t(cx, crate::i18n::Tr::DeleteConfirmBody)),
                    )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .justify_end()
                    .child(kit_button::button(
                        "confirm-cancel",
                        crate::i18n::t(cx, crate::i18n::Tr::Cancel),
                        ButtonKind::Secondary,
                        ButtonSize::Md,
                        true,
                        kit,
                        cx,
                        |this, _ev, _window, cx| {
                            this.confirm_delete = None;
                            cx.notify();
                        },
                    ))
                    .child(
                        div()
                            .id("confirm-delete-wrap")
                            .debug_selector(|| "confirm-delete-btn".to_string())
                            .child(kit_button::button(
                                "confirm-delete",
                                crate::i18n::t(cx, crate::i18n::Tr::Delete),
                                ButtonKind::Danger,
                                ButtonSize::Md,
                                true,
                                kit,
                                cx,
                                |this, _ev, _window, cx| this.perform_delete(cx),
                            )),
                    ),
            );
        Some(ui_kit::base::modal::overlay(
            &c.modal,
            &crate::i18n::tf(cx, crate::i18n::Tr::DeleteConfirmTitle, &[&c.name]),
            340.,
            body.into_any_element(),
            kit,
            cx,
            |this, _window, cx| {
                this.confirm_delete = None;
                cx.notify();
            },
        ))
    }

    /// tab 条溢出布局：逐 tab 测自然宽（标题按渲染同款字体 shape，其余为固定
    /// 件 = px_3×2 + gap_1×2 + 前缀图标/圆点 + 关闭钮 + 激活边框余量），判定
    /// 是否溢出、维护滚动上限，并在激活 tab 变化时把它滚入视野。
    /// 返回是否溢出（决定 ‹ › 按钮与视口裁切是否登场）。
    fn layout_tabs(&mut self, window: &Window, main_w: f32, cx: &App) -> bool {
        let mut font = window.text_style().font();
        font.family = "System UI".into();
        // 与 tab_button 同口径：标题 14 字截断 + 12.5px。
        let widths: Vec<f32> = self
            .tabs
            .iter()
            .map(|hh| {
                let title_s = hh.title(cx);
                let has_icon = hh.icon(cx).is_some();
                let title: String = title_s.chars().take(14).collect();
                let run = gpui::TextRun {
                    len: title.len(),
                    font: font.clone(),
                    color: Default::default(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let text_w = f32::from(
                    window
                        .text_system()
                        .shape_line(title.into(), px(12.5), &[run], None)
                        .width,
                );
                let lead = if has_icon { 13. } else { 7. };
                // 测宽略偏松无害（滚动范围稍宽）；偏紧会让绝对定位 strip 估宽
                // 不足、末位 tab 露不全，故向上取整再加边框余量。
                (24. + 8. + lead + text_w.ceil() + 16. + 2.).min(190.)
            })
            .collect();
        const GAP: f32 = 4.;
        let content_w =
            widths.iter().sum::<f32>() + GAP * self.tabs.len().saturating_sub(1) as f32;
        // 侧栏收起时标题栏头部占位 = 交通灯让位 + 展开按钮。
        let left_inset = if self.left_open { 0. } else { TRAFFIC_LIGHTS_W + 26. };
        let avail = (main_w - left_inset - 2. * TAB_STRIP_EDGE).max(0.);
        let overflow = content_w > avail;
        let view_w = if overflow { (avail - 2. * TAB_ARROW_W).max(0.) } else { avail };
        self.tab_scroll_max = (content_w - view_w).max(0.);
        if !overflow {
            self.tab_scroll_x = 0.;
            // 未溢出也刷新聚焦标记：避免陈旧标记在「溢出刚发生」时误判跳滚。
            self.tab_scroll_focus = self.active_id;
        } else {
            if self.tab_scroll_focus != self.active_id {
                self.tab_scroll_focus = self.active_id;
                let mut x = 0.;
                for (h, w) in self.tabs.iter().zip(&widths) {
                    if h.id(cx) == self.active_id {
                        if x < self.tab_scroll_x {
                            self.tab_scroll_x = x;
                        }
                        if x + w > self.tab_scroll_x + view_w {
                            self.tab_scroll_x = x + w - view_w;
                        }
                        break;
                    }
                    x += w + GAP;
                }
            }
            self.tab_scroll_x = self.tab_scroll_x.clamp(0., self.tab_scroll_max);
        }
        overflow
    }

    fn tab_button(&self, host: &AnyHost, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let id = host.id(cx);
        let active = id == self.active_id;
        let dot = host.state_dot(&pal, cx);
        let title: String = host.title(cx).chars().take(14).collect();
        let icon_name = host.icon(cx);
        let mut btn = div()
            .id(("tab", id as usize))
            .flex()
            .items_center()
            .gap_1()
            // 标题栏总高 38 不变：tab 高 30 + 顶部留 8，底边与标题栏底边齐平。
            // flex_none：溢出时由视口裁切 + ‹ › 滚动，tab 自身永不压缩。
            .h(px(30.))
            .mt(px(8.))
            .flex_none()
            .px_3()
            .max_w(px(190.))
            .overflow_hidden()
            .text_size(px(12.5))
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.activate_tab(id, cx);
                // 专用命令组跟随激活 tab 的服务器。
                this.refresh_tree(cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                    this.menu = Some(crate::sidebar::ContextMenu {
                        origin: ev.position,
                        target: crate::sidebar::MenuTarget::Tab(id),
                    });
                    cx.notify();
                }),
            );
        if active {
            // 浏览器式 tab：上圆角 + 三边描边 + 内容区同色，与下方控制台连成一体
            btn = btn
                .bg(pal.surface(pal.bg))
                .text_color(rgb(pal.text))
                .border_t_1()
                .border_l_1()
                .border_r_1()
                .border_color(rgb(pal.border))
                .rounded_tl(px(8.))
                .rounded_tr(px(8.));
        } else {
            btn = btn.text_color(rgb(pal.muted)).hover(|s| s.bg(pal.surface(pal.card)).rounded_tl(px(8.)).rounded_tr(px(8.)));
        }
        // 前缀图标与侧栏节点一致；状态以图标着色表达（无图标回退圆点）
        let leading = if let Some(icon_name) = icon_name.as_deref() {
            gpui::svg()
                .path(icons::asset_path(icon_name))
                .size(px(13.))
                .flex_none()
                .text_color(rgb(dot))
                .into_any_element()
        } else {
            div().size(px(7.)).flex_none().rounded_full().bg(rgb(dot)).into_any_element()
        };
        btn.child(leading)
            .child(div().child(title))
            .child(
                div()
                    .id(("tab-close", id as usize))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(16.))
                    .rounded_sm()
                    .text_color(rgb(pal.dim))
                    .text_size(px(11.))
                    .hover(|s| s.bg(rgb(pal.border)).text_color(rgb(pal.text)))
                    .child("×")
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                        // 阻止冒泡：父级 tab 按钮的激活会把已关闭的 tab 重新置为激活。
                        cx.stop_propagation();
                        this.close_tab_by_id(id, cx);
                    })),
            )
            .into_any_element()
    }


    fn render_titlebar(&self, tabs_overflow: bool, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let tabs: Vec<AnyElement> = self
            .tabs
            .iter()
            .map(|h| self.tab_button(h, cx))
            .collect();
        // tab 条视口：相对定位裁切容器，内部 strip 绝对定位按 -tab_scroll_x
        // 平移——tab 保持自然宽（flex_none 不收缩），溢出部分被视口裁掉。
        let viewport = div()
            .id("tab-strip-viewport")
            .relative()
            .flex_1()
            .h_full()
            .overflow_hidden()
            .child(
                div()
                    .id("tab-strip-inner")
                    .absolute()
                    .top_0()
                    .left(px(-self.tab_scroll_x))
                    .h_full()
                    .flex()
                    .items_end()
                    .gap_1()
                    .children(tabs),
            );
        // tab 条容器吃满标题栏剩余宽度：两侧 TAB_STRIP_EDGE 外边距（tab 之间
        // gap_1 不变）；溢出时视口两侧出 ‹ › 移动按钮。右侧剩余空白（未来窗口
        // 拖拽区）归入本容器；面板开合按钮在右缘全高工具栏。
        let mut strip = div()
            .id("tab-strip")
            .flex()
            .items_end()
            .flex_1()
            .h_full()
            .pl(px(TAB_STRIP_EDGE))
            .pr(px(TAB_STRIP_EDGE))
            .overflow_hidden();
        strip = if tabs_overflow {
            let (at_left, at_right) = (
                self.tab_scroll_x <= 0.5,
                self.tab_scroll_x >= self.tab_scroll_max - 0.5,
            );
            strip
                .child(self.tab_scroll_arrow(true, at_left, cx))
                .child(viewport)
                .child(self.tab_scroll_arrow(false, at_right, cx))
        } else {
            strip.child(viewport)
        };

        div()
            .flex()
            .items_end()
            .h(px(TITLEBAR_H))
            .bg(pal.surface(pal.panel))
            .border_b_1()
            .border_color(rgb(pal.divider()))
            .flex_none()
            // 侧栏收起时为 macOS 交通灯留位，并在其后放「展开侧栏」按钮；
            // 侧栏打开时交通灯落在侧栏顶部，tab 从中间区左缘开始。
            // 按钮在 h_full 包装内垂直居中——与侧栏打开态的顶部区同几何，
            // 开合切换位置零跳动。
            .children((!self.left_open).then(|| {
                div()
                    .flex()
                    .items_center()
                    .flex_none()
                    .h_full()
                    .child(div().w(px(TRAFFIC_LIGHTS_W)).flex_none().h_full())
                    .child(
                        div()
                            .id("tb-expand-left")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(26.))
                            .rounded_md()
                            .bg(pal.surface(pal.card))
                            .border_1()
                            .border_color(rgb(pal.border))
                            .shadow_sm()
                            .text_size(px(13.))
                            .text_color(rgb(pal.muted))
                            .hover(|s| s.bg(rgb(pal.border)).text_color(rgb(pal.text)))
                            .child("◧")
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _w, cx| {
                                this.left_open = true;
                                cx.notify();
                            })),
                    )
            }))
            // tab 条（新增入口在左侧树与 ⌘T，tab 条不再放「＋」）
            .child(strip)
            .into_any_element()
    }

    /// tab 条溢出时的左右移动按钮（到达边界呈禁用态；svg 必须显式传色，
    /// 见 [`svg_icon`] 注释）。
    fn tab_scroll_arrow(&self, left: bool, disabled: bool, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let icon = if left { "chevron-left" } else { "chevron-right" };
        let glyph = |color: u32| {
            gpui::svg()
                .path(icons::asset_path(icon))
                .size(px(13.))
                .flex_none()
                .text_color(rgb(color))
        };
        let mut btn = div()
            .id(if left { "tab-scroll-left" } else { "tab-scroll-right" })
            .flex()
            .items_center()
            .justify_center()
            .w(px(TAB_ARROW_W))
            .h_full()
            .flex_none();
        if disabled {
            btn = btn.child(glyph(pal.dim));
        } else {
            let dir = if left { -1.0 } else { 1.0 };
            btn = btn
                .cursor(CursorStyle::PointingHand)
                .hover(|s| s.bg(pal.surface(pal.card)))
                .child(glyph(pal.muted))
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                    this.tab_scroll_x = (this.tab_scroll_x + dir * TAB_SCROLL_STEP)
                        .clamp(0., this.tab_scroll_max);
                    cx.notify();
                }));
        }
        btn.into_any_element()
    }

    pub(crate) fn host_is_live(&self, cx: &App, host: &str, port: u16) -> bool {
        let in_tabs = self.tabs.iter().any(|h| match h {
            AnyHost::Ssh(h) => match &h.read(cx).kind {
                TabKind::Live { session, .. } => {
                    session.params.host == host && session.params.port == port
                }
                _ => false,
            },
            AnyHost::Rdp(_) => false,
        });
        in_tabs
            || self
                .popped
                .values()
                .any(|pw| matches!(&pw.host, AnyHost::Ssh(_)) && pw.key.1 == host && pw.key.2 == port)
    }

    fn render_right(&self, win_h: f32, cx: &Context<Self>) -> AnyElement {
        match self.right_page {
            RightPage::Dir => self.render_right_dir(win_h, cx),
            RightPage::SysInfo => self.render_sys_panel(win_h, cx),
            RightPage::Security => self.render_security_panel(win_h, cx),
            RightPage::Processes => self.render_procs_panel(win_h, cx),
            RightPage::Sessions => self.render_sessions_panel(win_h, cx),
        }
    }

    /// 右面板·目录页（标题行 + 路径行 + 树/传输区，中间分割线可拖——
    /// 同侧栏「树/快捷栏」模式；会话状态独立成页见 [`Self::render_sessions_panel`]）。
    fn render_right_dir(&self, win_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let host = match self.active_host(cx) {
            Some(AnyHost::Ssh(h)) => Some(h),
            _ => None,
        };
        let host_ref = host.as_ref();
        // 传输区有效高度（窗口过矮时钳制，持久值不动）；树区底部让位。
        let transfer_h =
            self.dir_transfer_h.min(crate::dir_panel::dir_transfer_max_h(win_h));
        div()
            .id("right-panel")
            .absolute()
            .top_0()
            // 钉在右缘工具栏左侧（工具栏常驻占最右 RIGHT_TOOLBAR_W）
            .right(px(RIGHT_TOOLBAR_W))
            .w(px(self.right_w))
            .h(px(win_h))
            .flex_col()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .overflow_hidden()
            .child(SessionHost::render_dir_title(host_ref, cx))
            .child(SessionHost::render_dir_path(host_ref, cx))
            .child(SessionHost::render_dir_area(
                host_ref,
                transfer_h + crate::dir_panel::DIR_SPLITTER_H,
                cx,
            ))
            .child(self.render_dir_splitter(transfer_h, cx))
            .child(SessionHost::render_transfer_list(host_ref, transfer_h, cx))
            // 左缘宽度拖柄（最上层）
            .child(self.render_right_width_handle(cx))
            .into_any_element()
    }

    /// 右面板·会话状态页：按 tab 列连接状态/流量/时长；结构与系统信息页
    /// 同构：标题行 + 滚动内容 + 宽度拖柄。
    fn render_sessions_panel(&self, win_h: f32, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let mut rows: Vec<AnyElement> = Vec::new();
        for host_any in &self.tabs {
            let host = host_any;
            let h_repr = host.title(cx);
            let (color, state) = host.state_text(&pal, self.loc, cx);
            let h_id = host.id(cx);
            let is_ssh_live = matches!(
                host,
                AnyHost::Ssh(h) if matches!(h.read(cx).kind, TabKind::Live { .. })
            );
            let (down, up, dur) = match host {
                AnyHost::Ssh(h) => match &h.read(cx).kind {
                    TabKind::Live { session, opened_at, .. } => {
                        let (i, o) = session.stats.bytes();
                        (fmt_bytes(i), fmt_bytes(o), fmt_duration(self.loc, opened_at.elapsed().as_secs()))
                    }
                    _ => ("—".into(), "—".into(), "—".into()),
                },
                // RDP 会话无流量口径，展示连接时长于 state 列即可。
                AnyHost::Rdp(h) => match &h.read(cx).kind {
                    crate::rdp_host::RdpKind::Live { opened_at, .. } => (
                        "—".into(),
                        "—".into(),
                        fmt_duration(self.loc, opened_at.elapsed().as_secs()),
                    ),
                    _ => ("—".into(), "—".into(), "—".into()),
                },
            };
            let _ = is_ssh_live;
            let active = h_id == self.active_id;
            let stat_tab_id = h_id;
            let mut row = div()
                    .id(("stat", h_id as usize))
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .cursor_pointer()
                    .border_color(rgb(pal.divider()))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                        this.activate_tab(stat_tab_id, cx);
                    }));
            if active {
                row = row.bg(rgb(pal.border));
            }
            let mut row = row
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().size(px(7.)).rounded_full().bg(rgb(color)))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(pal.text))
                                    .child(h_repr.chars().take(16).collect::<String>()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(10.5))
                                    .text_color(rgb(pal.dim))
                                    .flex()
                                    .justify_end()
                                    .child(state),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(10.5))
                            .text_color(rgb(pal.muted))
                            .child(format!("↓ {down}"))
                            .child(format!("↑ {up}"))
                            .child(format!("⏱ {dur}")),
                    );
            // P2P 会话：链路（直连/中继）+ 双端公网出口。
            if let AnyHost::Ssh(h) = host {
                if let TabKind::Live { session, .. } = &h.read(cx).kind {
                    if matches!(session.params.transport, Transport::Iroh { .. }) {
                        for line in h.read(cx).net_rows(&pal, self.loc) {
                            row = row.child(line);
                        }
                    }
                }
            }
            rows.push(row.into_any_element());
        }
        let content_w = (self.right_w - 14.).max(120.);
        let area = div()
            .id("session-area")
            .absolute()
            .top(px(crate::dir_panel::DIR_TITLE_H))
            .bottom_0()
            .left_0()
            .right_0();
        let body = if rows.is_empty() {
            area.flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .px_3()
                        .text_size(px(11.))
                        .text_color(rgb(pal.dim))
                        .child(crate::i18n::t(cx, crate::i18n::Tr::SessionEmptyHint)),
                )
                .into_any_element()
        } else {
            area.child(
                ScrollArea::new(
                    self.sessions_scroll.clone(),
                    div()
                        .id("session-rows")
                        .w(px(content_w))
                        .flex()
                        .flex_col()
                        .children(rows),
                )
                .theme(pal.kit()),
            )
            .into_any_element()
        };
        div()
            .id("right-panel-sessions")
            .absolute()
            .top_0()
            .right(px(RIGHT_TOOLBAR_W))
            .w(px(self.right_w))
            .h(px(win_h))
            .flex_col()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .overflow_hidden()
            .child(self.render_sessions_title(cx))
            .child(body)
            .child(self.render_right_width_handle(cx))
            .into_any_element()
    }

    /// 会话状态页标题行：「会话状态 · 服务器名」。
    fn render_sessions_title(&self, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let mut row = div()
            .id("session-title")
            .flex()
            .items_center()
            .h(px(crate::dir_panel::DIR_TITLE_H))
            .px_3()
            .flex_none()
            .text_size(px(11.))
            .text_color(rgb(pal.dim))
            .child(div().child(crate::i18n::t(cx, crate::i18n::Tr::SessionStatus)));
        if let Some(host) = self.active_host(cx) {
            let name: String = host.title(cx).chars().take(18).collect();
            row = row.child(div().text_color(rgb(pal.muted)).child(format!(" · {name}")));
        }
        row.into_any_element()
    }

    /// 右缘全高工具栏：上半是右面板的工具按钮（页面切换；点击激活中的工具收起面板），
    /// 钉底是右栏开合与设置。全部带多语言 tooltip（系统文字一律走 i18n）。
    fn render_right_toolbar(&self, win_h: f32, cx: &Context<Self>, rdp_active: bool) -> AnyElement {
        let pal = self.theme();
        if rdp_active {
            // RDP：桌面即内容——只保留设置入口。
            return div()
                .id("right-toolbar")
                .absolute()
                .top_0()
                .right_0()
                .w(px(RIGHT_TOOLBAR_W))
                .h(px(win_h))
                .flex()
                .flex_col()
                .items_center()
                .pt(px(6.))
                .gap_1()
                .bg(pal.surface(pal.panel))
                .border_l_1()
                .border_color(rgb(pal.divider()))
                .child(div().flex_1())
                .child(self.toolbar_button(
                    "rt-settings",
                    |fg: u32| svg_icon(icons::COG, 15., fg).into_any_element(),
                    false,
                    crate::i18n::Tr::TipSettings,
                    cx,
                    |this, _w, cx| this.open_settings(cx),
                ))
                .into_any_element();
        }
        let dir_active = self.right_open && self.right_page == RightPage::Dir;
        let sys_active = self.right_open && self.right_page == RightPage::SysInfo;
        div()
            .id("right-toolbar")
            .absolute()
            .top_0()
            .right_0()
            .w(px(RIGHT_TOOLBAR_W))
            .h(px(win_h))
            .flex()
            .flex_col()
            .items_center()
            .pt(px(6.))
            .gap_1()
            .bg(pal.surface(pal.panel))
            .border_l_1()
            .border_color(rgb(pal.divider()))
            .child(self.toolbar_button(
                "rt-dir",
                |fg: u32| svg_icon(if dir_active { icons::FOLDER_OPEN } else { icons::FOLDER }, 15., fg),
                dir_active,
                crate::i18n::Tr::TipToolDir,
                cx,
                |this, _w, cx| this.select_right_page(RightPage::Dir, cx),
            ))
            .child(self.toolbar_button(
                "rt-sys",
                |fg: u32| svg_icon(icons::MONITOR, 15., fg),
                sys_active,
                crate::i18n::Tr::TipToolSys,
                cx,
                |this, _w, cx| this.select_right_page(RightPage::SysInfo, cx),
            ))
            .child(self.toolbar_button(
                "rt-sec",
                |fg: u32| svg_icon(icons::SHIELD, 15., fg),
                self.right_open && self.right_page == RightPage::Security,
                crate::i18n::Tr::TipToolSec,
                cx,
                |this, _w, cx| this.select_right_page(RightPage::Security, cx),
            ))
            .child(self.toolbar_button(
                "rt-sessions",
                |fg: u32| svg_icon(icons::ACTIVITY, 15., fg),
                self.right_open && self.right_page == RightPage::Sessions,
                crate::i18n::Tr::TipToolSessions,
                cx,
                |this, _w, cx| this.select_right_page(RightPage::Sessions, cx),
            ))
            .child(self.toolbar_button(
                "rt-procs",
                |fg: u32| svg_icon(icons::ROWS, 15., fg),
                self.right_open && self.right_page == RightPage::Processes,
                crate::i18n::Tr::TipToolProcs,
                cx,
                |this, _w, cx| this.select_right_page(RightPage::Processes, cx),
            ))
            .child(div().flex_1())
            .child(self.toolbar_button(
                "rt-toggle-right",
                |fg: u32| div().text_size(px(15.)).text_color(rgb(fg)).child("◨").into_any_element(),
                self.right_open,
                crate::i18n::Tr::TipToggleSidebar,
                cx,
                |this, w, cx| this.toggle_right(w, cx),
            ))
            .child(self.toolbar_button(
                "rt-settings",
                |fg: u32| svg_icon(icons::COG, 15., fg),
                false,
                crate::i18n::Tr::TipSettings,
                cx,
                |this, _w, cx| this.open_settings(cx),
            ))
            .into_any_element()
    }

    /// 工具栏按钮：内容构建器（收前景色——svg 必须显式着色，见 svg_icon）+
    /// 激活态 + 多语言 tooltip + 点击。激活 = 强调色 + 卡片底；未激活 hover 浮起。
    fn toolbar_button(
        &self,
        id: &'static str,
        content: impl FnOnce(u32) -> AnyElement,
        active: bool,
        tip: crate::i18n::Tr,
        cx: &Context<Self>,
        f: impl Fn(&mut AppUi, &mut Window, &mut Context<AppUi>) + 'static,
    ) -> AnyElement {
        let pal = self.theme();
        let kit = pal.kit();
        let fg = if active { pal.accent } else { pal.muted };
        let mut b = div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(30.))
            .rounded_md()
            .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| f(this, window, cx)))
            // tooltip builder 每次弹出时执行：语言/主题切换后的新提示即时生效。
            .tooltip(move |_, cx| {
                ui_kit::base::tooltip::tip(crate::i18n::t(cx, tip), kit, cx)
            });
        b = if active {
            b.text_color(rgb(pal.accent)).bg(pal.surface(pal.card))
        } else {
            b.text_color(rgb(pal.muted)).hover(|s| s.bg(pal.surface(pal.card)))
        };
        b.child(content(fg)).into_any_element()
    }

    /// 右面板左缘宽度拖柄：按下锚定（鼠标 x、当前宽度），向左拖变宽，持久化 right.width。
    pub(crate) fn render_right_width_handle(&self, cx: &Context<Self>) -> AnyElement {
        let drag = RightWidthDrag(self.right_width_drag.clone());
        div()
            .id("right-width-handle")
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
                    *this.right_width_drag.lock().expect("right width drag lock") = Some((x, this.right_w));
                }),
            )
            .on_drag(drag, move |_, _, _, cx| cx.new(|_| crate::sidebar::SplitterGhost))
            .on_drag_move(cx.listener(|this, e: &gpui::DragMoveEvent<RightWidthDrag>, _w, cx| {
                this.on_right_width_drag(e, cx);
            }))
            .into_any_element()
    }

    fn on_right_width_drag(&mut self, e: &gpui::DragMoveEvent<RightWidthDrag>, cx: &mut Context<Self>) {
        if !e.event.dragging() {
            *self.right_width_drag.lock().expect("right width drag lock") = None;
            return;
        }
        let x: f32 = e.event.position.x.into();
        let state = e.drag(cx).0.clone();
        let mut anchor = state.lock().expect("right width drag lock");
        let &mut (start_x, start_w) = anchor.get_or_insert((x, self.right_w));
        // 左缘往左拖 = 面板变宽（与侧栏右缘拖柄方向相反）
        let w = (start_w + (start_x - x)).clamp(RIGHT_MIN_W, RIGHT_MAX_W);
        if w != self.right_w {
            self.right_w = w;
            self.db.set_setting("right.width", &format!("{w}"));
            cx.notify();
        }
    }

    fn render_center(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let pal = self.theme();
        let Some(host) = self.tabs.iter().find(|h| h.id(cx) == self.active_id) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(pal.surface(pal.bg))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(pal.dim))
                        .child(crate::i18n::t(cx, crate::i18n::Tr::EmptyTabsHint)),
                )
                .into_any_element();
        };
        // 像素级：center 区域显式宽高（不再依赖 stretch/percentage 解析）
        let (win_w, win_h): (f32, f32) = {
            let sz = window.viewport_size();
            (sz.width.into(), sz.height.into())
        };
        let rdp_active = matches!(host, AnyHost::Rdp(_));
        let center_w = if rdp_active { self.center_w_rdp(win_w) } else { self.center_w(win_w) };
        let center_h = (win_h - TITLEBAR_H).max(0.);
        // RDP 宿主：三态渲染（连接日志/桌面视图/失败页）。
        if let AnyHost::Rdp(rdp_host) = host {
            return self.render_center_rdp(rdp_host, center_w, center_h, cx);
        }
        let AnyHost::Ssh(host) = host else { unreachable!("上面已分派") };
        // 先把渲染所需的宿主数据拷出（避免跨闭包借用 cx）。
        let (title, host_id, kind) = {
            let h = host.read(cx);
            (h.title.clone(), h.id, h.kind.clone())
        };
        match kind {
            TabKind::Connecting { .. } => {
                // 展示名 = 别名（title 建立时已按 别名>host>NodeID前8 位解析）。
                div()
                    .absolute()
                    .top_0()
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
                    .into_any_element()
            }
            TabKind::Live { term, session, opened_at } => {
                let term_handle = term.read(cx).focus_handle().clone();
                if !term_handle.is_focused(window) {
                    window.focus(&term_handle);
                }
                let (down, up) = session.stats.bytes();
                let user = session.params.username.clone();
                // 链路标签（仅 P2P）：直连/中继/混合，探测完成前显示「检测中」。
                let path_chip = host.read(cx).net_path_chip(cx);
                let rtt_ms = host.read(cx).net.as_ref().and_then(|n| n.rtt_ms);
                // 注意：终端区不能用嵌套列里的 flex_1（gpui 0.2.2 实测高度塌 0，
                // 终端空白），改为绝对定位：终端填 [0, 状态栏高]，状态栏钉底。
                let term_h = (center_h - 26.).max(0.);
                // 虚拟滚动：终端内容由 grid 的 display_offset 管理，
                // ScrollArea 只画滚动条并把拖拽换算成 scroll_to（0=最老）。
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
                let host_disconnect = host.clone();
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    // 不铺底色：终端默认背景自带 alpha，再铺一层表面色会二次压暗
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(center_w))
                            .h(px(term_h))
                            .child(scroll_area::ScrollArea::virtual_y(
                                self.term_scroll_state.clone(),
                                term,
                                (max_hist - offset) as f32,
                                max_hist as f32,
                                screen_rows as f32,
                                term_h,
                                move |top: f32, w, cx| goto(&top, w, cx),
                            )
                            .theme(self.theme().kit())),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px((center_h - 26.).max(0.)))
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
                                fmt_duration(self.loc, opened_at.elapsed().as_secs())
                            )),
                    )
                    .child(div().flex_1())
                    .children(
                        // 会话往返延迟（实测；随承流路径变化）：≤30ms 绿 / ≤80ms 黄 / 更高红。
                        rtt_ms.map(|ms| {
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
                            }),
                    )
                    .child(
                        div()
                            .id(("btn-tab-disconnect", host_id as usize))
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
                                    .on_click(move |_ev: &ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        host_disconnect.update(cx, |h, cx| h.disconnect(cx));
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            TabKind::Failed { error, .. } => {
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(center_w))
                    .h(px(center_h))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .bg(pal.surface(pal.bg))
                    .child(div().text_size(px(15.)).text_color(rgb(pal.error)).child(crate::i18n::tf(cx, crate::i18n::Tr::ConnFailed, &[&title])))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(pal.muted))
                            .max_w(px(480.))
                            .child(error),
                    )
                    // 过程日志随失败保留——定位卡在哪个阶段。
                    .child(host.read(cx).render_connect_log(cx))
                    .child({
                        let host_retry = host.clone();
                        div()
                            .flex()
                            .gap_3()
                            .child(
                                div()
                                    .id(("btn-retry", host_id as usize))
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
                                    .on_click(move |_ev: &ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        host_retry.update(cx, |h, cx| h.retry(cx));
                                    }),
                            )
                            .child(
                                div()
                                    .id(("btn-close-failed", host_id as usize))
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
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _w, cx| {
                                        this.close_tab_by_id(host_id, cx);
                                    })),
                            )
                    })
                    .into_any_element()
            }
        }
    }

    /// RDP 中间区：连接中（日志）/ 桌面 / 失败（重试）三态。
    fn render_center_rdp(
        &self,
        host: &Entity<crate::rdp_host::RdpHost>,
        center_w: f32,
        center_h: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        let pal = self.theme();
        let h = host.read(cx);
        let (title, host_id) = (h.title.clone(), h.id);
        match &h.kind {
            crate::rdp_host::RdpKind::Connecting { .. } => div()
                .absolute()
                .top_0()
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
                .child(h.render_connect_log(cx))
                .into_any_element(),
            crate::rdp_host::RdpKind::Live { view, width, height, .. } => div()
                .absolute()
                .top_0()
                .left_0()
                .w(px(center_w))
                .h(px(center_h))
                .child(view.clone())
                .child(
                    div()
                        .absolute()
                        .bottom_0()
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
                        )
                        .child(div().flex_1())
                        .child({
                            let hd = host.clone();
                            div()
                                .id(("rdp-disconnect", host_id as usize))
                                .px_2()
                                .h(px(18.))
                                .flex()
                                .items_center()
                                .rounded_sm()
                                .text_size(px(11.))
                                .text_color(rgb(pal.error))
                                .border_1()
                                .border_color(rgb(pal.border))
                                .hover(|st| st.border_color(rgb(pal.error)))
                                .child(crate::i18n::t(cx, crate::i18n::Tr::Disconnect))
                                .on_click(
                                    move |_ev: &ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        hd.update(cx, |h, cx| h.disconnect(cx));
                                    },
                                )
                        }),
                )
                .into_any_element(),
            crate::rdp_host::RdpKind::Failed { error, .. } => div()
                .absolute()
                .top_0()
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
                .child(h.render_connect_log(cx))
                .child({
                    let hr = host.clone();
                    let this_close = cx.entity().clone();
                    div()
                        .flex()
                        .gap_3()
                        .child(
                            div()
                                .id(("rdp-retry", host_id as usize))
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
                                    move |_ev: &ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        hr.update(cx, |h, cx| h.retry(cx));
                                    },
                                ),
                        )
                        .child(
                            div()
                                .id(("rdp-close", host_id as usize))
                                .h(px(30.))
                                .px_5()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .border_1()
                                .border_color(rgb(pal.border))
                                .text_color(rgb(pal.muted))
                                .text_size(px(13.))
                                .hover(|st| st.border_color(rgb(pal.error)))
                                .child(crate::i18n::t(cx, crate::i18n::Tr::Close))
                                .on_click(
                                    move |_ev: &ClickEvent, _w: &mut gpui::Window, cx: &mut gpui::App| {
                                        this_close.update(cx, |ui, cx| ui.close_tab_by_id(host_id, cx));
                                    },
                                ),
                        )
                })
                .into_any_element(),
        }
    }

    /// 机器配置摘要（"2C 4G 60G"）写回服务器节点（宿主 sysinfo 探针回调）。
    /// 与库内值一致时跳过（不刷树）。
    pub(crate) fn apply_server_spec(
        &mut self,
        params: &ConnectParams,
        spec: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.db.server_by_addr(&params.host, params.port).cloned() else { return };
        let NodeKind::Server(mut data) = node.kind else { return };
        if data.spec == spec {
            return;
        }
        data.spec = spec.to_string();
        self.db.update_node(node.id, &node.name, NodeKind::Server(data));
        self.refresh_tree(cx);
    }

    /// 激活 tab：置激活 + 记录最近使用序（MRU）+ 面板 interest 同步（目录补取
    /// 经宿主闸门）。需要联动树的调用方（tab 点击/新连接）随后自行 refresh_tree。
    fn activate_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        self.active_id = id;
        self.tab_mru.retain(|&x| x != id);
        self.tab_mru.insert(0, id);
        self.sync_interest(cx);
        cx.notify();
    }


}

// Div 便捷：条件样式放这里，避免装饰性 trait 扩散。

/// lucide 图标元素（svg 资产）。**必须显式传色**：gpui 0.2.2 的 Svg 只在自身
/// `style.text.color` 存在时绘制（svg.rs `zip(style.text.color)`），父级 div 的
/// text_color 只进文本样式栈、继承不进来——不传色的 svg 静默不画。
pub(crate) fn svg_icon(name: &str, size: f32, color: u32) -> AnyElement {
    gpui::svg()
        .path(icons::asset_path(name))
        .size(px(size))
        .flex_none()
        .text_color(rgb(color))
        .into_any_element()
}

fn mock_params(port: u16) -> ConnectParams {
    ConnectParams {
        host: "127.0.0.1".into(),
        port,
        username: mock::MOCK_USER.into(),
        auth: AuthMethod::Password(mock::MOCK_PASS.into()),
        cols: 100,
        rows: 30,
        transport: Transport::Tcp,
    }
}

impl Render for AppUi {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 背景效果对账：模糊/主题系列变化 → 同步主窗口背景模式 + 全局模糊 tint
        // （开窗时的 WindowOptions 只管初值；tint 枚举全部窗口的模糊视图——
        // gpui 的模糊默认跟系统外观，浅色系统+浅色底 app 会糊成浅色，深色主题
        // 文字看不清，故按主题系列接管为 VibrantDark/VibrantLight）。
        let fx = theme::bg_fx(cx);
        let tint_dark = !theme::is_light(cx);
        if fx != self.applied_fx || tint_dark != self.applied_tint {
            self.applied_fx = fx;
            self.applied_tint = tint_dark;
            window.set_background_appearance(fx.window_appearance());
            ui_kit::platform::set_blur_tint(tint_dark);
        }
        let pal = self.theme();
        // 像素级布局：gpui 0.2.2 的 stretch/percentage/flex_1 高度链不可靠
        // （终端容器实测塌 0），所有顶层区域用显式像素尺寸钉死。
        let (win_w, win_h): (f32, f32) = {
            let sz = window.viewport_size();
            (sz.width.into(), sz.height.into())
        };
        // RDP 会话右侧零占位：main-column（标题栏+内容容器）与 tab 条布局
        // 同步用宽口径，否则容器把桌面裁回窄宽。
        let active_is_rdp = self
            .active_host(cx)
            .is_some_and(|h| matches!(h, AnyHost::Rdp(_)));
        let main_w = if active_is_rdp { self.center_w_rdp(win_w) } else { self.center_w(win_w) };
        // tab 条溢出布局（测宽/钳制/激活 tab 滚入视野）需 &mut + Window，渲染前算好。
        let tabs_overflow = self.layout_tabs(window, main_w, cx);

        let titlebar = self.render_titlebar(tabs_overflow, cx);
        let left = self.left_open.then(|| self.render_sidebar(window, cx));
        let center = self.render_center(window, cx);
        // RDP 会话无面板数据面（目录/系统/进程皆为 SSH 专属）：右面板隐藏，
        // 工具栏保留（仅设置入口——RDP 形态）。
        let right = (!active_is_rdp)
            .then(|| self.right_open.then(|| self.render_right(win_h, cx)))
            .flatten();
        let right_toolbar = self.render_right_toolbar(win_h, cx, active_is_rdp);
        let overlay = self.render_menu_overlay(window, cx);
        let confirm = self.render_confirm_modal(cx);
        let overwrite = self.render_overwrite_modal(cx);
        let notice = self.render_notice(win_w);

        div()
            .id("root")
            .size_full()
            .relative()
            .flex()
            // 根不铺底色：侧栏/标题栏/终端各自铺**单层**表面色——根再铺一层
            // 会与面板色双层复合（50%×50%=75%），与单层的中部不一致且压暗模糊。
            .text_color(rgb(pal.text))
            .text_size(px(13.))
            .font_family("System UI")
            .on_action(cx.listener(|this, _: &NewTab, w, cx| this.new_tab(w, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, w, cx| this.close_active_tab(w, cx)))
            .on_action(cx.listener(|this, _: &NextTab, _w, cx| this.cycle_tab(1, cx)))
            .on_action(cx.listener(|this, _: &PrevTab, _w, cx| this.cycle_tab(-1, cx)))
            .on_action(cx.listener(|this, _: &ToggleLeft, w, cx| this.toggle_left(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleRight, w, cx| this.toggle_right(w, cx)))
            .children(left)
            .child(
                div()
                    .id("main-column")
                    // 文档流内排在侧栏之后（x=侧栏宽），同时作为 body 等
                    // absolute 子元素的定位上下文；不可改成 absolute（会脱流
                    // 落到 x=0 盖住侧栏）。
                    .relative()
                    .w(px(main_w))
                    .h(px(win_h))
                    .overflow_hidden()
                    .child(titlebar)
                    // body 高度链：flex_1 在"父高度为拉伸解析值"时会塌 0（终端容器
                    // 实测 bounds=598x0），改绝对定位钉死 [标题栏底, 窗口底]。
                    .child(
                        div()
                            .id("body")
                            .absolute()
                            .top(px(TITLEBAR_H))
                            .left_0()
                            .w(px(main_w))
                            .h(px((win_h - TITLEBAR_H).max(0.)))
                            .overflow_hidden()
                            .child(center),
                    ),
            )
            // 右侧状态面板：root 层绝对定位，钉右缘工具栏左侧（main_w 已扣除其宽度）
            .children(right)
            // 右缘全高工具栏：常驻（面板收起时也提供开合入口）；RDP 仅设置。
            .child(right_toolbar)
            .children(overlay)
            .children(confirm)
            .children(overwrite)
            .children(notice)
    }
}
