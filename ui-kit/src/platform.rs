//! 平台样式补丁（macOS）。
//!
//! gpui 的窗口模糊（`WindowBackgroundAppearance::Blurred`）底层是
//! NSVisualEffectView（material=Selection，tint 跟随**系统**外观）——系统处于
//! 浅色模式时，浅色背景 app 在窗口下方会被糊成**浅色**，深色主题的浅色文字
//! 就看不清了。[`set_blur_tint`] 按宿主主题接管这些视图的 appearance：
//! 深色主题 → VibrantDark（深色毛玻璃，底下再白也糊成深底）、亮色 → VibrantLight。
//!
//! macOS 27 起还有第二处接管：`Selection` 材质的图层树不再包含
//! CABackdropLayer（负责采样窗口背后内容的高斯模糊层），而 gpui
//! BlurredView 的 `updateLayer` 又会把材质的着色层全部剥掉（背景置空、
//! 隐藏 CAChameleonLayer、移除 colorSaturate 滤镜），剥完什么都不剩——
//! 窗口呈现纯透明（模糊失效）。因此 macOS 27+ 上同时把材质换成仍带
//! backdrop 层的语义材质 `underWindowBackground`，着色层同样会被 gpui
//! 剥掉，只剩纯模糊，观感与旧系统的 Selection 一致。
//!
//! 全局枚举 NSApp 全部窗口的模糊视图统一设置（幂等，可反复调用）；
//! gpui 在 开窗/重新开启模糊 时会重建视图，重建后需再调一次。

/// 给全部窗口的模糊视图（NSVisualEffectView）设置外观 tint；
/// macOS 27+ 同时修复材质（见模块注释）。
/// `dark = true` → VibrantDark（深色毛玻璃）；false → VibrantLight。
#[cfg(target_os = "macos")]
pub fn set_blur_tint(dark: bool) {
    unsafe { mac::tint_all(dark) };
}

#[cfg(not(target_os = "macos"))]
pub fn set_blur_tint(_dark: bool) {}

#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::CString;

    use objc::msg_send;
    use objc::rc::autoreleasepool;
    use objc::runtime::Object;
    use objc::{class, sel, sel_impl};

    const VIBRANT_DARK: &str = "NSAppearanceNameVibrantDark";
    const VIBRANT_LIGHT: &str = "NSAppearanceNameVibrantLight";

    /// `NSVisualEffectMaterialUnderWindowBackground`：语义即「采样窗口背后」，
    /// macOS 27 上其图层树仍含 CABackdropLayer（Selection 已不含）。
    const UNDER_WINDOW_BACKGROUND: isize = 21;

    /// NSOperatingSystemVersion（NSInteger × 3），`isOperatingSystemAtLeastVersion:`
    /// 的按值入参。用 BOOL 返回值的方法而非读版本结构体，绕开 objc_msgSend
    /// 的结构体返回在 x86_64 上要走 objc_msgSend_stret 的坑。
    #[repr(C)]
    struct OperatingSystemVersion {
        major: isize,
        minor: isize,
        patch: isize,
    }

    /// 当前系统是否 >= 指定主版本。
    unsafe fn is_macos_at_least(major: isize) -> bool {
        unsafe {
            let info: *mut Object = msg_send![class!(NSProcessInfo), processInfo];
            let version = OperatingSystemVersion { major, minor: 0, patch: 0 };
            let at_least: bool =
                msg_send![info, isOperatingSystemAtLeastVersion: version];
            at_least
        }
    }

    /// 枚举 NSApp 所有窗口 contentView 的一级子视图，把 NSVisualEffectView
    /// （含 gpui 的 BlurredView 子类）的 appearance 设为指定 vibrancy；
    /// macOS 27+ 另把材质换成仍带 backdrop 模糊层的 underWindowBackground。
    /// 没有运行中的 NSApplication（如单测）时安全返回。
    pub unsafe fn tint_all(dark: bool) {
        unsafe {
            let app: *mut Object = msg_send![class!(NSApplication), sharedApplication];
            if app.is_null() {
                return;
            }
            let windows: *mut Object = msg_send![app, windows];
            if windows.is_null() {
                return;
            }
            let appearance = new_vibrancy_appearance(dark);
            let fix_material = is_macos_at_least(27);
            let count: usize = msg_send![windows, count];
            for i in 0..count {
                let win: *mut Object = msg_send![windows, objectAtIndex: i];
                let content: *mut Object = msg_send![win, contentView];
                if content.is_null() {
                    continue;
                }
                let subs: *mut Object = msg_send![content, subviews];
                if subs.is_null() {
                    continue;
                }
                let n: usize = msg_send![subs, count];
                for j in 0..n {
                    let sub: *mut Object = msg_send![subs, objectAtIndex: j];
                    let is_effect: bool =
                        msg_send![sub, isKindOfClass: class!(NSVisualEffectView)];
                    if is_effect {
                        // appearance 只管毛玻璃明暗倾向（见模块注释）。
                        let _: () = msg_send![sub, setAppearance: appearance];
                        if fix_material {
                            // macOS 27：Selection 材质失 backdrop 层，gpui 剥完
                            // 着色层后什么都不剩（纯透明）。换 underWindowBackground
                            // 恢复背后采样；材质变更触发层重建，gpui 的 updateLayer
                            // 剥色逻辑随之重跑，最终只剩纯模糊。
                            // 注意 HudWindow 仍不可用：自渲染材质不采样背后内容。
                            let _: () =
                                msg_send![sub, setMaterial: UNDER_WINDOW_BACKGROUND];
                            let _: () = msg_send![sub, setNeedsDisplay: true];
                        }
                    }
                }
            }
        }
    }

    /// 构造 vibrancy NSAppearance（appearanceNamed 返回自动释放对象，
    /// 包池调用避免无池环境告警/泄漏——本函数调用频率极低，代价可忽略）。
    unsafe fn new_vibrancy_appearance(dark: bool) -> *mut Object {
        unsafe {
            autoreleasepool(|| {
                let name = CString::new(if dark { VIBRANT_DARK } else { VIBRANT_LIGHT })
                    .expect("vibrancy appearance name");
                let name: *mut Object =
                    msg_send![class!(NSString), stringWithUTF8String: name.as_ptr()];
                msg_send![class!(NSAppearance), appearanceNamed: name]
            })
        }
    }
}
