//! 应用自更新命令。
//!
//! 查、下、校验、装都在 `crate::update` 里（不依赖 Tauri，能单独测）。
//! 这里只管三件事：把下载进度推给界面、给一个取消开关、装完重启进程。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};

use crate::error::{AppError, AppResult};
use crate::shell::AppShell;
use crate::update::{self, ReleaseInfo};

/// 前端订阅的下载进度事件名。改这里必须同步改 `src/lib/updater.ts`。
pub const UPDATE_PROGRESS: &str = "apilot://update-progress";

/// 「发现新版本」事件。启动后自动检查查到新版时发一次，前端据此挂一条提示。
pub const UPDATE_AVAILABLE: &str = "apilot://update-available";

/// 正在进行的下载的取消开关。同一时间只允许一次下载 —— 界面上的按钮也只有
/// 一个状态，多开只会让两个任务抢同一个 `.part` 文件。
#[derive(Default)]
pub struct DownloadState {
    cancel: Mutex<Option<Arc<AtomicBool>>>,
}

/// 查最新版本。**没有新版时** `has_update` 为 false，`release` 是 null。
#[derive(Serialize)]
pub struct UpdateCheck {
    has_update: bool,
    current: &'static str,
    release: Option<ReleaseInfo>,
}

#[tauri::command]
pub async fn check_update(shell: State<'_, Arc<AppShell>>) -> AppResult<UpdateCheck> {
    let current = env!("CARGO_PKG_VERSION");
    // 设置只在拼客户端时用一下（代理 + 是否走镜像），取完就放掉 —— 不把 Arc
    // 带过 await（铁律：async 里不跨 await 持锁/长活引用）。
    let settings = shell.settings().as_ref().clone();
    let release = update::check(current, &settings)
        .await
        .map_err(AppError::Msg)?;
    let has_update = !release.asset_name.is_empty();
    Ok(UpdateCheck {
        has_update,
        current,
        release: has_update.then_some(release),
    })
}

/// 取消正在进行的下载。没有下载在跑时什么也不做。
#[tauri::command]
pub fn cancel_update_download(state: State<'_, DownloadState>) {
    if let Ok(slot) = state.cancel.lock() {
        if let Some(flag) = slot.as_ref() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

/// 一键更新：查 → 下 → 校验 → 装 → 自动重启。
///
/// 界面只调这一个命令，进度走 [`UPDATE_PROGRESS`]。**装完这一条就退出进程** ——
/// macOS / Windows 要替换的是正在运行的程序文件，不退出就换不干净；换完之后
/// 由那段脱离的脚本把新版拉起来（见 `update::install` 的说明）。
#[tauri::command]
pub async fn apply_update(
    app: AppHandle,
    shell: State<'_, Arc<AppShell>>,
    state: State<'_, DownloadState>,
) -> AppResult<()> {
    let settings = shell.settings().as_ref().clone();
    let release = update::check(env!("CARGO_PKG_VERSION"), &settings)
        .await
        .map_err(AppError::Msg)?;
    if release.asset_name.is_empty() {
        return Err(AppError::Msg("已经是最新版本".into()));
    }

    let cancel = Arc::new(AtomicBool::new(false));
    {
        // 守卫只活在这个块里：下面要 await，不能跨 await 持锁。
        let mut slot = state.cancel.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return Err(AppError::Msg("上一次更新还没结束".into()));
        }
        *slot = Some(cancel.clone());
    }

    let emitter = app.clone();
    let progress = move |done: u64, total: Option<u64>| {
        let _ = emitter.emit(
            UPDATE_PROGRESS,
            serde_json::json!({ "phase": "downloading", "downloaded": done, "total": total }),
        );
    };
    let downloaded = update::download(&release, &settings, Some(&cancel), Some(&progress)).await;
    if let Ok(mut slot) = state.cancel.lock() {
        *slot = None;
    }
    let file = downloaded.map_err(AppError::Msg)?;

    let _ = app.emit(
        UPDATE_PROGRESS,
        serde_json::json!({ "phase": "installing" }),
    );
    let installed = update::install(&file).map_err(AppError::Msg)?;
    tracing::info!(message = installed.message(), "更新：安装步骤已完成");
    if let update::Installed::Ready(_) = installed {
        // deb 已经装到磁盘上，本进程还在跑旧版 —— 由外壳退出后拉起新版。
        update::relaunch_after_exit().map_err(AppError::Msg)?;
    }
    let _ = app.emit(
        UPDATE_PROGRESS,
        serde_json::json!({ "phase": "restarting" }),
    );

    // 给前端一点时间把「正在重启」画出来，然后干净地退出。替换脚本已经在等
    // 本进程退出，这里退得越早，新版起来得越快。
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        handle.exit(0);
    });
    Ok(())
}
