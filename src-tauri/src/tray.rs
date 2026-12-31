//! 系统托盘：`close_to_tray` 开启时，关闭窗口只隐藏到托盘，网关继续在后台跑。
//!
//! 托盘图标只在开关打开时才存在 —— 关着时应用行为和引入这个功能之前完全一致，
//! 不在菜单栏多挂一个图标；开关在设置页切完立即生效，不用重启。

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Runtime};

const TRAY_ID: &str = "apilot-tray";
const MENU_SHOW: &str = "show-window";
const MENU_QUIT: &str = "quit-app";

/// 按设置创建或移除托盘图标。重复调用安全。
pub fn sync<R: Runtime>(app: &AppHandle<R>, enabled: bool) {
    if enabled {
        // 已经存在就不重建：每次改别的设置都重来一遍会把托盘图标闪一下。
        if app.tray_by_id(TRAY_ID).is_some() {
            return;
        }
        if let Err(e) = create(app) {
            tracing::warn!("创建托盘图标失败: {e}");
        }
    } else {
        let _ = app.remove_tray_by_id(TRAY_ID);
    }
}

fn create<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, MENU_SHOW, "显示主窗口", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, MENU_QUIT, "退出 Apilot", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quit])?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        // 左键留给「显示主窗口」，菜单走右键 —— 和常见托盘应用一致。
        .show_menu_on_left_click(false)
        .tooltip("Apilot — 本地 LLM API 网关")
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_SHOW => show_main(app),
            // `exit` 直接走 ExitRequested → 现有退出路径会停网关、落库，
            // 所以这里不需要绕过什么；它也不会触发 CloseRequested 被拦下来。
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

/// 把主窗口重新端出来。窗口可能被隐藏（托盘模式）或只是最小化了。
pub fn show_main<R: Runtime>(app: &AppHandle<R>) {
    // macOS 上应用若被隐藏过（Dock 菜单），窗口 `show` 之后仍可能不显示，先恢复应用。
    #[cfg(target_os = "macos")]
    let _ = app.show();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}
