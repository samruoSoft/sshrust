//! RDP 客户端验证 spike：连接（NLA/HYBRID）→ 收帧 → 存 PNG + 输入回环验证。
//!
//! 与 app 生产路径同版本批次（ironrdp connector 0.12 / session 0.13 /
//! tokio 0.12 / tls 0.3 rustls-ring），对 rdp-mock（ironrdp-server 0.13）跑通即
//! 证明 app 侧引擎的依赖组合与协议链路可行。
//!
//! 用法：rdp-spike --host 127.0.0.1 [--port 33890] [-u test] [-p test]
//!                 [--seconds 5] [-o out.png] [--input-test]

#![allow(clippy::print_stdout)]

use std::time::Duration;

use anyhow::Context as _;
use tokio::net::TcpStream;

use ironrdp_async::{connect_begin, connect_finalize, mark_as_upgraded, Framed, FramedRead, FramedWrite, NetworkClient};
use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, Credentials as RdpCredentials, DesktopSize,
};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
use ironrdp_pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp_pdu::rdp::client_info::PerformanceFlags;
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::TokioStream;

fn main() -> anyhow::Result<()> {
    let mut host = String::new();
    let mut port: u16 = 33890;
    let mut user = "test".to_string();
    let mut pass = "test".to_string();
    let mut seconds: u64 = 5;
    let mut out = "spike_rdp.png".to_string();
    let mut input_test = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--host" => host = args.next().context("--host needs value")?,
            "--port" => port = args.next().context("--port")?.parse()?,
            "-u" | "--user" => user = args.next().context("--user")?,
            "-p" | "--pass" => pass = args.next().context("--pass")?,
            "--seconds" => seconds = args.next().context("--seconds")?.parse()?,
            "-o" | "--output" => out = args.next().context("-o")?,
            "--input-test" => input_test = true,
            _ => anyhow::bail!("unknown arg {a}"),
        }
    }
    anyhow::ensure!(!host.is_empty(), "--host required");

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(run(host, port, user, pass, seconds, out, input_test))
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

type TcpFramed = Framed<TokioStream<TcpStream>>;
type TlsFramed = Framed<TokioStream<ironrdp_tls::TlsStream<TcpStream>>>;

async fn run(
    host: String,
    port: u16,
    username: String,
    password: String,
    seconds: u64,
    out: String,
    input_test: bool,
) -> anyhow::Result<()> {
    let addr = format!("{host}:{port}");

    // —— 连接（X.224 协商 → TLS → CredSSP/NLA → 会话激活） ——
    let tcp = TcpStream::connect(&addr).await.context("TCP connect")?;
    tcp.set_nodelay(true).ok();
    let client_addr = tcp.local_addr().context("local addr")?;

    let mut framed: TcpFramed = Framed::new(tcp);
    let mut connector = ClientConnector::new(client_config(username, password), client_addr);

    let should_upgrade = connect_begin(&mut framed, &mut connector)
        .await
        .context("connect_begin")?;
    // framed 交还裸 TcpStream（协商期无残余缓冲才可直接复用同一 socket）。
    let raw_tcp = framed.into_inner_no_leftover();

    // TLS 升级：自签名直接接受（DangerouslyAcceptInvalidCertificate，与产品默认一致）。
    let (tls_stream, cert) = ironrdp_tls::upgrade(raw_tcp, &host)
        .await
        .context("TLS upgrade")?;
    println!("[spike] TLS ok");

    // CredSSP 公钥绑定材料：对端证书 SubjectPublicKey 的 DER 字节。
    // upgrade 返回已解析的 x509 证书，直接取 SubjectPublicKey 的 DER 字节。
    let server_public_key = cert
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .context("pubkey bits aligned")?
        .to_owned();

    let upgraded = mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed: TlsFramed = Framed::new(tls_stream);
    let mut network_client = NoKdcClient;
    let connection_result = connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut network_client,
        host.clone().try_into()?,
        server_public_key,
        None,
    )
    .await
    .and_then(ConnectionOutcome::into_connected)
    .context("connect_finalize")?;
    println!(
        "[spike] connected! desktop {}x{}",
        connection_result.desktop_size.width, connection_result.desktop_size.height
    );

    // —— 活跃期：收帧 + 可选输入注入 ——
    let mut image = DecodedImage::new(
        ironrdp_graphics::image_processing::PixelFormat::RgbA32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );
    let mut active_stage = ActiveStageBuilder {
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

    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let input_at = if input_test { Some(deadline - Duration::from_secs(2)) } else { None };
    let mut input_sent = false;
    let mut input_db = ironrdp_input::Database::new();
    let mut frames: u64 = 0;

    loop {
        let next_input_at = match (input_at, input_sent) {
            (Some(at), false) => at,
            _ => tokio::time::Instant::now() + Duration::from_secs(3600),
        };
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            _ = tokio::time::sleep_until(next_input_at), if input_at.is_some() && !input_sent => {
                input_sent = true;
                send_test_input(&mut framed, &mut input_db).await?;
            }
            res = framed.read_pdu() => {
                let (action, payload) = res.context("read frame")?;
                let outputs = active_stage
                    .process(&mut image, action, &payload, framed.last_read_at())
                    .context("process frame")?;
                for o in outputs {
                    match o {
                        ActiveStageOutput::ResponseFrame(f) => framed.write_all(&f).await.context("write response")?,
                        ActiveStageOutput::GraphicsUpdate(_) => frames += 1,
                        ActiveStageOutput::Terminate(reason) => {
                            println!("[spike] terminated: {reason:?}");
                            return save_png(&image, &out, frames);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    save_png(&image, &out, frames)
}

async fn send_test_input<S>(framed: &mut Framed<S>, db: &mut ironrdp_input::Database) -> anyhow::Result<()>
where
    S: FramedRead + FramedWrite,
{
    use ironrdp_input::{MouseButton, MousePosition, Operation, Scancode};
    // 1) 按一次 A 键（scancode 0x1E）→ mock 翻转底色。
    let events = db.apply([
        Operation::KeyPressed(Scancode::from_u8(false, 0x1E)),
        Operation::KeyReleased(Scancode::from_u8(false, 0x1E)),
    ]);
    write_input(framed, events).await?;
    // 2) 鼠标移动到 (200, 300) → mock 画十字标。
    let events = db.apply([Operation::MouseMove(MousePosition { x: 200, y: 300 })]);
    write_input(framed, events).await?;
    // 3) 左键按下/释放。
    let events = db.apply([
        Operation::MouseButtonPressed(MouseButton::Left),
        Operation::MouseButtonReleased(MouseButton::Left),
    ]);
    write_input(framed, events).await?;
    println!("[spike] test input sent (key A / move / click)");
    Ok(())
}

async fn write_input<S>(
    framed: &mut Framed<S>,
    events: smallvec::SmallVec<[ironrdp_pdu::input::fast_path::FastPathInputEvent; 2]>,
) -> anyhow::Result<()>
where
    S: FramedRead + FramedWrite,
{
    use ironrdp_pdu::input::fast_path::FastPathInput;
    use ironrdp_pdu::{Encode as _, WriteCursor};
    if events.is_empty() {
        return Ok(());
    }
    let pdu = FastPathInput::new(events.to_vec())?;
    let mut buf = vec![0u8; pdu.size()];
    let mut cur = WriteCursor::new(&mut buf);
    pdu.encode(&mut cur)?;
    framed.write_all(&buf).await?;
    Ok(())
}

fn save_png(image: &DecodedImage, out: &str, frames: u64) -> anyhow::Result<()> {
    let img: image::ImageBuffer<image::Rgba<u8>, _> = image::ImageBuffer::from_raw(
        u32::from(image.width()),
        u32::from(image.height()),
        image.data().to_vec(),
    )
    .context("image buffer")?;
    img.save(out).with_context(|| format!("save {out}"))?;
    println!("[spike] done: {frames} graphics updates -> {out}");
    Ok(())
}

fn client_config(username: String, password: String) -> ironrdp_connector::Config {
    ironrdp_connector::Config {
        credentials: RdpCredentials::UsernamePassword { username, password },
        domain: None,
        enable_tls: false,     // 传统标准安全（无 NLA 的 RDP over TLS）
        enable_credssp: true,  // NLA（默认）
        enable_standard_rdp_security: false,
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize { width: 1024, height: 768 },
        monitor_layout: None,
        bitmap: None,
        client_build: 0,
        client_name: "sshrust-spike".to_owned(),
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
