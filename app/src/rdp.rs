//! RDP 连接引擎（IronRDP 客户端封装）：连接/认证/收帧/输入注入。
//!
//! 职责边界：本模块只做协议与线程/通道编排，不做 UI——对上以 flume 通道交付
//! [`RdpEvent`]（步骤/首帧尺寸/帧数据/结束），对下接收 [`RdpInput`]（键鼠）。
//! 宿主（rdp_host.rs）与视图（DesktopView）各自消费对应通道。
//!
//! 技术要点（spike 已验证，见 spike/src/main.rs）：
//! - 异步路径：ironrdp-tokio Framed + ironrdp-tls upgrade（自签名直接接受，
//!   DangerouslyAcceptInvalidCertificate——内网主流做法，MITM 风险见 README 边界）；
//! - NLA(CredSSP/NTLMv2) 默认；失败自动降级一次「标准 RDP 安全层」
//!   （enable_tls，对应 IronRDP #1469 / sspi#651 域环境场景）；
//! - 帧：DecodedImage(RgbA32) 累积位图更新，每个 GraphicsUpdate 拷出全帧并
//!   RGBA→BGRA 换序（gpui RenderImage 字节序），通道容量 1 + 满即丢 = 帧合并；
//! - 输入：ironrdp-input Database 维护键鼠状态机，把事件差分成 FastPathInput
//!   PDU 写回连接。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use ironrdp_async::{connect_begin, connect_finalize, mark_as_upgraded, Framed, FramedRead, FramedWrite, NetworkClient};
use ironrdp_input::{MouseButton, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::input::fast_path::FastPathInput;
use ironrdp_pdu::{Encode as _, WriteCursor};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::TokioStream;
use tokio::net::TcpStream;

use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, Credentials as RdpCredentials, DesktopSize,
};

/// 一帧远程桌面（BGRA，gpui RenderImage 可直接消费）。
pub(crate) struct RdpFrame {
    pub width: u16,
    pub height: u16,
    /// 换序后的 BGRA 像素（len = w*h*4）。
    pub bgra: Vec<u8>,
}

/// 引擎 → 宿主事件（连接步骤实时上报/首帧尺寸/帧数据/结束）。
pub(crate) enum RdpEvent {
    Step(RdpStep),
    /// 会话激活（协商出的桌面尺寸）。
    Connected { width: u16, height: u16 },
    Frame(RdpFrame),
    /// 连接结束（Err 带错误串；Ok(()) = 对端正常关闭）。
    Finished(Result<(), String>),
}

/// 连接步骤（与 SSH ConnectStep 同形，喂宿主 connect_log 展示）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RdpStep {
    Tcp,
    Tls,
    Nla,
    Session,
    /// 首帧到达（Live 时机）。
    FirstFrame,
}

/// 视图 → 引擎输入（键鼠）。
#[derive(Clone, Copy, Debug)]
pub(crate) enum RdpInput {
    KeyPressed(u16),
    KeyReleased(u16),
    MouseMove { x: u16, y: u16 },
    MousePressed(MouseButton),
    MouseReleased(MouseButton),
    Wheel { vertical: bool, units: i16 },
    /// 锁键状态同步（CapsLock/NumLock）。
    Sync { caps: bool, num: bool },
}

/// 引擎句柄：取消连接 + 输入通道。
#[derive(Clone)]
pub(crate) struct RdpHandle {
    cancel: Arc<AtomicBool>,
    input_tx: flume::Sender<RdpInput>,
}

impl RdpHandle {
    pub fn send_input(&self, input: RdpInput) {
        let _ = self.input_tx.send(input);
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// RDP 连接参数（用户名+密码；TCP 直连——P2P 穿透见 README 边界）。
#[derive(Clone, Debug)]
pub(crate) struct RdpParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

/// NTLM 无 KDC 网络请求——空实现（仅 Kerberos 路径会调用）。
struct NoKdcClient;

impl NetworkClient for NoKdcClient {
    async fn send(
        &mut self,
        _request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> ironrdp_connector::ConnectorResult<Vec<u8>> {
        Err(ironrdp_connector::general_err!("no KDC network client (NTLM only)"))
    }
}

type TlsFramed = Framed<TokioStream<ironrdp_tls::TlsStream<TcpStream>>>;

/// 拉起引擎（RUNTIME 上跑异步全流程），返回句柄与事件通道。
pub(crate) fn spawn_engine(params: RdpParams) -> (RdpHandle, flume::Receiver<RdpEvent>) {
    let (ev_tx, ev_rx) = flume::bounded::<RdpEvent>(1);
    let (input_tx, input_rx) = flume::unbounded::<RdpInput>();
    let cancel = Arc::new(AtomicBool::new(false));
    let handle = RdpHandle { cancel: cancel.clone(), input_tx };
    super::RUNTIME
        .get()
        .expect("tokio runtime")
        .spawn(engine_main(params, ev_tx, input_rx, cancel));
    (handle, ev_rx)
}

async fn engine_main(
    params: RdpParams,
    ev_tx: flume::Sender<RdpEvent>,
    input_rx: flume::Receiver<RdpInput>,
    cancel: Arc<AtomicBool>,
) {
    let result = run_session(&params, &ev_tx, &input_rx, &cancel).await;
    let _ = ev_tx.send(RdpEvent::Finished(result));
}

async fn run_session(
    params: &RdpParams,
    ev_tx: &flume::Sender<RdpEvent>,
    input_rx: &flume::Receiver<RdpInput>,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    // NLA 失败自动降级标准 TLS 安全层一次（域环境 CredSSP 拒绝场景）。
    match run_once(params, ev_tx, input_rx, cancel, true).await {
        Ok(()) => Ok(()),
        Err(e) if is_nla_failure(&e) && !cancel.load(Ordering::Relaxed) => {
            let _ = ev_tx.send(RdpEvent::Step(RdpStep::Tls));
            run_once(params, ev_tx, input_rx, cancel, false).await
        }
        Err(e) => Err(e),
    }
}

/// CredSSP/NLA 阶段的失败（凭据错不降级——降级也救不回，只有协议层问题才值得试）。
fn is_nla_failure(e: &str) -> bool {
    e.contains("CredSSP") || e.contains("credssp") || e.contains("TLS alert")
}

async fn run_once(
    params: &RdpParams,
    ev_tx: &flume::Sender<RdpEvent>,
    input_rx: &flume::Receiver<RdpInput>,
    cancel: &Arc<AtomicBool>,
    nla: bool,
) -> Result<(), String> {
    let addr = format!("{}:{}", params.host, params.port);
    let _ = ev_tx.send(RdpEvent::Step(RdpStep::Tcp));
    // 丢包型防火墙（云安全组默认拒绝）会让 connect 挂 ~75s——8s 超时封顶，
    // 报错带排查方向。
    let tcp = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(&addr))
        .await
        .map_err(|_| {
            format!(
                "TCP 连接超时 {addr}：确认远程桌面已开启、端口号正确、\
                 服务器防火墙与云安全组已放行该端口"
            )
        })?
        .map_err(|e| format!("TCP: {e}"))?;
    tcp.set_nodelay(true).ok();
    let client_addr = tcp.local_addr().map_err(|e| e.to_string())?;

    let mut framed: Framed<TokioStream<TcpStream>> = Framed::new(tcp);
    let mut connector =
        ClientConnector::new(client_config(params, nla), client_addr);

    let should_upgrade = connect_begin(&mut framed, &mut connector)
        .await
        .map_err(|e| format!("negotiate: {e}"))?;
    let raw_tcp = framed.into_inner_no_leftover();

    let _ = ev_tx.send(RdpEvent::Step(RdpStep::Tls));
    // 自签名直接接受（见模块注释；证书指纹确认+记忆是后续迭代）。
    let (tls_stream, cert) = ironrdp_tls::upgrade(raw_tcp, &params.host)
        .await
        .map_err(|e| format!("TLS: {e}"))?;
    let server_public_key = cert
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .ok_or("证书公钥对齐异常")?
        .to_owned();

    let _ = ev_tx.send(RdpEvent::Step(RdpStep::Nla));
    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed: TlsFramed = Framed::new(tls_stream);
    let mut network_client = NoKdcClient;
    let server_name: ironrdp_connector::ServerName = params
        .host
        .clone()
        .try_into()
        .expect("ServerName 从字符串构造不会失败");
    let connection_result = connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut network_client,
        server_name,
        server_public_key,
        None,
    )
    .await
    .and_then(ConnectionOutcome::into_connected)
    .map_err(|e| format!("auth: {e}"))?;

    let _ = ev_tx.send(RdpEvent::Step(RdpStep::Session));
    let _ = ev_tx.send(RdpEvent::Connected {
        width: connection_result.desktop_size.width,
        height: connection_result.desktop_size.height,
    });

    let mut image = DecodedImage::new(
        ironrdp_graphics::image_processing::PixelFormat::RgbA32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );
    let mut active_stage: ActiveStage = ActiveStageBuilder {
        static_channels: connection_result.static_channels,
        user_channel_id: connection_result.user_channel_id,
        io_channel_id: connection_result.io_channel_id,
        message_channel_id: connection_result.message_channel_id,
        share_id: connection_result.share_id,
        compression_type: connection_result.compression_type,
        enable_server_pointer: connection_result.enable_server_pointer,
        pointer_software_rendering: connection_result.pointer_software_rendering,
    }
    .build();
    let mut input_db = ironrdp_input::Database::new();
    let mut first_frame = true;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(());
        }
        let read = framed.read_pdu();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                // 取消轮询节拍（read_pdu 无限阻塞时也要能响应取消）。
            }
            inp = input_rx.recv_async() => {
                let Ok(inp) = inp else { return Ok(()) };
                let ops = match inp {
                    RdpInput::KeyPressed(c) => vec![Operation::KeyPressed(Scancode::from_u16(c))],
                    RdpInput::KeyReleased(c) => vec![Operation::KeyReleased(Scancode::from_u16(c))],
                    RdpInput::MouseMove { x, y } => {
                        vec![Operation::MouseMove(MousePosition { x, y })]
                    }
                    RdpInput::MousePressed(b) => vec![Operation::MouseButtonPressed(b)],
                    RdpInput::MouseReleased(b) => vec![Operation::MouseButtonReleased(b)],
                    RdpInput::Wheel { vertical, units } => {
                        vec![Operation::WheelRotations(WheelRotations { is_vertical: vertical, rotation_units: units })]
                    }
                    RdpInput::Sync { caps, num } => {
                        let ev = ironrdp_input::synchronize_event(false, num, caps, false);
                        match write_input(&mut framed, std::iter::once(ev).collect()).await {
                            Ok(()) => continue,
                            Err(e) => return Err(format!("input: {e}")),
                        }
                    }
                };
                let events = input_db.apply(ops);
                if let Err(e) = write_input(&mut framed, events.to_vec()).await {
                    return Err(format!("input: {e}"));
                }
            }
            res = read => {
                let (action, payload) = res.map_err(|e| format!("read: {e}"))?;
                let outputs = active_stage
                    .process(&mut image, action, &payload, framed.last_read_at())
                    .map_err(|e| format!("decode: {e}"))?;
                for out in outputs {
                    match out {
                        ActiveStageOutput::ResponseFrame(f) => {
                            framed.write_all(&f).await.map_err(|e| format!("write: {e}"))?;
                        }
                        ActiveStageOutput::GraphicsUpdate(_) => {
                            if first_frame {
                                first_frame = false;
                                let _ = ev_tx.send(RdpEvent::Step(RdpStep::FirstFrame));
                            }
                            // 拷出全帧 → BGRA；通道满即丢（帧合并，保最新）。
                            let frame = snapshot_bgra(&image);
                            let _ = ev_tx.try_send(RdpEvent::Frame(frame));
                        }
                        ActiveStageOutput::Terminate(reason) => {
                            return Err(format!("会话结束: {reason:?}"));
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

/// 全帧快照：RGBA → BGRA 换序（gpui RenderImage 字节序）。
fn snapshot_bgra(image: &DecodedImage) -> RdpFrame {
    let (w, h) = (image.width(), image.height());
    let mut bgra = image.data().to_vec();
    for px in bgra.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    RdpFrame { width: w, height: h, bgra }
}

async fn write_input<S>(
    framed: &mut Framed<S>,
    events: Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent>,
) -> std::io::Result<()>
where
    S: FramedRead + FramedWrite,
{
    if events.is_empty() {
        return Ok(());
    }
    let pdu = FastPathInput::new(events)
        .map_err(|e| std::io::Error::other(format!("fastpath input: {e}")))?;
    let mut buf = vec![0u8; pdu.size()];
    let mut cur = WriteCursor::new(&mut buf);
    pdu.encode(&mut cur)
        .map_err(|e| std::io::Error::other(format!("encode input: {e}")))?;
    framed.write_all(&buf).await
}

fn client_config(params: &RdpParams, nla: bool) -> ironrdp_connector::Config {
    use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
    use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
    use ironrdp_pdu::rdp::client_info::PerformanceFlags;
    ironrdp_connector::Config {
        credentials: RdpCredentials::UsernamePassword {
            username: params.username.clone(),
            password: params.password.clone(),
        },
        domain: None,
        enable_tls: !nla,       // 降级路径：标准 RDP 安全层（RDP over TLS，无 NLA）
        enable_credssp: nla,    // 默认 NLA（CredSSP/NTLMv2）
        enable_standard_rdp_security: false,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize { width: 1280, height: 800 },
        monitor_layout: None,
        bitmap: None,
        client_build: 0,
        client_name: "sshrust".to_owned(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        #[cfg(target_os = "macos")]
        platform: MajorPlatformType::MACINTOSH,
        #[cfg(not(target_os = "macos"))]
        platform: MajorPlatformType::UNIX,
        enable_server_pointer: true,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        compression_type: None,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        performance_flags: PerformanceFlags::default(),
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        hardware_id: None,
        license_cache: None,
        timezone_info: ironrdp_pdu::rdp::client_info::TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: ironrdp_pdu::rdp::capability_sets::RailSupportLevel::empty(),
    }
}

// ---------- 键名 → RDP scancode（Set 1，US 布局近似） ----------

/// gpui Keystroke.key（逻辑键名）→ RDP scancode（0xE0 前缀表示扩展键）。
/// 返回 None = 无映射（交给远端忽略）。
pub(crate) fn scancode_for(key: &str) -> Option<u16> {
    Some(match key {
        // 字母与数字
        "a" => 0x1E, "b" => 0x30, "c" => 0x2E, "d" => 0x20, "e" => 0x12,
        "f" => 0x21, "g" => 0x22, "h" => 0x23, "i" => 0x17, "j" => 0x24,
        "k" => 0x25, "l" => 0x26, "m" => 0x32, "n" => 0x31, "o" => 0x18,
        "p" => 0x19, "q" => 0x10, "r" => 0x13, "s" => 0x1F, "t" => 0x14,
        "u" => 0x16, "v" => 0x2F, "w" => 0x11, "x" => 0x2D, "y" => 0x15,
        "z" => 0x2C,
        "0" => 0x0B, "1" => 0x02, "2" => 0x03, "3" => 0x04, "4" => 0x05,
        "5" => 0x06, "6" => 0x07, "7" => 0x08, "8" => 0x09, "9" => 0x0A,
        // 功能键
        "f1" => 0x3B, "f2" => 0x3C, "f3" => 0x3D, "f4" => 0x3E, "f5" => 0x3F,
        "f6" => 0x40, "f7" => 0x41, "f8" => 0x42, "f9" => 0x43, "f10" => 0x44,
        "f11" => 0x57, "f12" => 0x58,
        // 编辑/控制
        "escape" => 0x01, "backspace" => 0x0E, "tab" => 0x0F, "enter" => 0x1C,
        "space" => 0x39, "capslock" => 0x3A,
        // 符号（US 布局主行）
        "minus" => 0x0C, "equal" => 0x0D,
        "bracketleft" => 0x1A, "bracketright" => 0x1B, "backslash" => 0x2B,
        "semicolon" => 0x27, "quote" => 0x28, "backquote" => 0x29,
        "comma" => 0x33, "period" => 0x34, "slash" => 0x35,
        // 扩展键（0xE0 前缀）
        "left" => 0xE04B, "right" => 0xE04D, "up" => 0xE048, "down" => 0xE050,
        "home" => 0xE047, "end" => 0xE04F,
        "pageup" => 0xE049, "pagedown" => 0xE051,
        "insert" => 0xE052, "delete" => 0xE053,
        "printscreen" => 0xE037, "scrolllock" => 0x46,
        "pause" => 0xE046,
        // 修饰键（gpui 一般经 modifiers 报告，但有些键盘单独发 key）
        "shift" => 0x2A, "control" => 0x1D, "alt" => 0x38,
        _ => return None,
    })
}

/// 修饰键 → RDP scancode（左右不分侧：左位近似）。
pub(crate) mod modifier_codes {
    pub const CTRL: u16 = 0x1D;
    pub const SHIFT: u16 = 0x2A;
    pub const ALT: u16 = 0x38;
    /// macOS ⌘ / Windows 键（扩展键）。
    pub const META: u16 = 0xE05B;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancode_table_basics() {
        assert_eq!(scancode_for("a"), Some(0x1E));
        assert_eq!(scancode_for("enter"), Some(0x1C));
        assert_eq!(scancode_for("left"), Some(0xE04B));
        assert_eq!(scancode_for("nonexistent"), None);
    }

    #[test]
    fn bgra_swap() {
        let frame = RdpFrame { width: 1, height: 1, bgra: vec![1, 2, 3, 4] };
        // 换序逻辑内联在 snapshot_bgra，此处验证语义：RGBA(1,2,3,4) → BGRA(3,2,1,4)。
        let mut px = frame.bgra;
        px.swap(0, 2);
        assert_eq!(px, vec![3, 2, 1, 4]);
    }
}
