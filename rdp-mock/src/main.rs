//! sshrust 的 RDP mock 服务端（--mock-rdp-demo 的对端）。
//!
//! 基于 ironrdp-server 的 RdpServer 框架（官方 examples/server.rs 的裁剪版）：
//! - HYBRID（NLA/CredSSP）安全层，凭据 user/pass（与 app 的 mock 参数一致）；
//! - 自签名证书：rcgen 启动时生成，写临时文件后经 TlsIdentityCtx 加载
//!   （ironrdp-server 只收 PEM 路径，不做内存证书）；
//! - Display：1024x768 帧缓冲 —— 蓝绿渐变底 + 移动方块（验证持续帧更新与脏区）
//!   + 收到键鼠事件后的即时反应（按键切换底色、鼠标位置画十字标），
//!   输入回环（app 侧发 scancode → 画面变化）由此可被自动化断言；
//! - Input：KeyboardEvent/MouseEvent 写入共享状态（stdout 打点）。
//!
//! 用法：rdp-mock [--bind 127.0.0.1:33890] [--user test] [--pass test] [--width] [--height]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use async_trait::async_trait;

use ironrdp_connector::DesktopSize;
use ironrdp_server::{
    BitmapUpdate, Credentials, DisplayUpdate, KeyboardEvent, MouseEvent, PixelFormat, RdpServer,
    RdpServerDisplay, RdpServerDisplayUpdates, RdpServerInputHandler, TlsIdentityCtx,
};

/// Display 与 Input handler 的共享桌面状态。
struct Desktop {
    width: u16,
    height: u16,
    /// 帧计数（动画相位）。
    tick: u64,
    /// 键盘事件计数（按键一次翻转一次底色）。
    key_flips: u64,
    /// 最近一次鼠标位置（画十字标）。
    cursor: Option<(u16, u16)>,
}

fn main() -> anyhow::Result<()> {
    let mut bind: SocketAddr = "127.0.0.1:33890".parse().unwrap();
    let mut user = "test".to_string();
    let mut pass = "test".to_string();
    let mut width = 1024u16;
    let mut height = 768u16;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--bind" => bind = args.next().context("--bind needs value")?.parse().context("bad bind addr")?,
            "--user" => user = args.next().context("--user needs value")?,
            "--pass" => pass = args.next().context("--pass needs value")?,
            "--width" => width = args.next().context("--width needs value")?.parse().context("bad width")?,
            "--height" => height = args.next().context("--height needs value")?.parse().context("bad height")?,
            _ => anyhow::bail!("unknown arg: {a}"),
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(run(bind, user, pass, width, height))
}

async fn run(
    bind: SocketAddr,
    user: String,
    pass: String,
    width: u16,
    height: u16,
) -> anyhow::Result<()> {
    // 自签名证书（PEM 落临时目录；进程退出由 OS 清理）。
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let dir = std::env::temp_dir().join(format!("sshrust-rdp-mock-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    std::fs::write(&cert_path, cert.cert.pem())?;
    std::fs::write(&key_path, cert.key_pair.serialize_pem())?;

    let identity =
        TlsIdentityCtx::init_from_paths(&cert_path, &key_path).context("TLS identity")?;
    let acceptor = identity.make_acceptor().context("TLS acceptor")?;

    let desktop = Arc::new(Mutex::new(Desktop {
        width,
        height,
        tick: 0,
        key_flips: 0,
        cursor: None,
    }));

    let mut server = RdpServer::builder()
        .with_addr(bind)
        .with_hybrid(acceptor, identity.pub_key)
        .with_input_handler(InputHandler { desktop: desktop.clone() })
        .with_display_handler(DisplayHandler { desktop })
        .build();
    server.set_credentials(Some(Credentials { username: user, password: pass, domain: None }));

    eprintln!("rdp-mock listening on {bind}");
    Ok(server.run().await?)
}

struct InputHandler {
    desktop: Arc<Mutex<Desktop>>,
}

impl RdpServerInputHandler for InputHandler {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let mut d = self.desktop.lock().unwrap();
        d.key_flips = d.key_flips.wrapping_add(1);
        eprintln!("[mock] key {event:?} (flip #{})", d.key_flips);
    }

    fn mouse(&mut self, event: MouseEvent) {
        let mut d = self.desktop.lock().unwrap();
        match event {
            MouseEvent::Move { x, y } => {
                d.cursor = Some((x, y));
            }
            other => eprintln!("[mock] mouse {other:?}"),
        }
    }
}

struct DisplayHandler {
    desktop: Arc<Mutex<Desktop>>,
}

#[async_trait]
impl RdpServerDisplay for DisplayHandler {
    async fn size(&mut self) -> DesktopSize {
        let d = self.desktop.lock().unwrap();
        DesktopSize { width: d.width, height: d.height }
    }

    async fn updates(&mut self) -> anyhow::Result<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(Updates { desktop: self.desktop.clone() }))
    }
}

struct Updates {
    desktop: Arc<Mutex<Desktop>>,
}

#[async_trait]
impl RdpServerDisplayUpdates for Updates {
    async fn next_update(&mut self) -> anyhow::Result<Option<DisplayUpdate>> {
        // 10fps：动画足够流畅，演示/回归都够用。
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let mut d = self.desktop.lock().unwrap();
        d.tick = d.tick.wrapping_add(1);
        let (w, h, tick, flips, cursor) = (d.width, d.height, d.tick, d.key_flips, d.cursor);
        drop(d);

        // 全帧更新：底色随 key_flips 翻转（蓝↔绿），渐变相位随 tick 移动，
        // 中央方块走八字轨迹，鼠标位置画十字标。
        let mut data = vec![0u8; usize::from(w) * usize::from(h) * 4];
        let base: (u8, u8, u8) = if flips % 2 == 0 { (30, 90, 160) } else { (30, 140, 90) };
        for y in 0..h {
            for x in 0..w {
                let i = (usize::from(y) * usize::from(w) + usize::from(x)) * 4;
                let grad = (x / 8).wrapping_add(tick as u16 & 0x3f).min(255) as u8;
                data[i] = base.0.saturating_add(grad / 4);
                data[i + 1] = base.1.saturating_add(grad / 3);
                data[i + 2] = base.2.saturating_sub(grad / 4);
                data[i + 3] = 255;
            }
        }
        // 移动方块（64x64，八字轨迹）。
        let phase = (tick as f64) * 0.05;
        let bx = (w as f64 / 2.0 + (w as f64 / 3.0) * phase.sin()) as u16;
        let by = (h as f64 / 2.0 + (h as f64 / 4.0) * (phase * 2.0).sin()) as u16;
        paint_rect(&mut data, w, h, bx.saturating_sub(32), by.saturating_sub(32), 64, 64, [240, 200, 60, 255]);
        // 鼠标十字标。
        if let Some((cx, cy)) = cursor {
            paint_rect(&mut data, w, h, cx.saturating_sub(8), cy, 16, 2, [255, 90, 90, 255]);
            paint_rect(&mut data, w, h, cx, cy.saturating_sub(8), 2, 16, [255, 90, 90, 255]);
        }

        let stride = usize::from(w) * 4;
        Ok(Some(DisplayUpdate::Bitmap(BitmapUpdate {
            x: 0,
            y: 0,
            width: std::num::NonZeroU16::new(w).expect("w>0"),
            height: std::num::NonZeroU16::new(h).expect("h>0"),
            format: PixelFormat::BgrA32,
            data: data.into(),
            stride: std::num::NonZeroUsize::new(stride).expect("w>0"),
        })))
    }
}

fn paint_rect(
    data: &mut [u8],
    surf_w: u16,
    surf_h: u16,
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    rgba: [u8; 4],
) {
    for yy in y..y.saturating_add(h).min(surf_h) {
        for xx in x..x.saturating_add(w).min(surf_w) {
            let i = (usize::from(yy) * usize::from(surf_w) + usize::from(xx)) * 4;
            data[i..i + 4].copy_from_slice(&rgba);
        }
    }
}
