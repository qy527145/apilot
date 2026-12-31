//! 应用级命令：版本信息与设置读写。

use std::sync::Arc;

use serde::Serialize;
use tauri::State;
use tauri_plugin_autostart::ManagerExt;

use crate::commands::takeover::restart_codex_daemon;
use crate::config::settings::ModelPolicy;
use crate::config::AppSettings;
use crate::error::{AppError, AppResult};
use crate::shell::AppShell;
use crate::takeover::clients::{self, ClientId};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub apilot_home: String,
    pub db_path: String,
    /// 日志目录。打包后的窗口程序没有控制台，用户排障全靠这里。
    pub log_dir: String,
    pub started_at: i64,
}

#[tauri::command]
pub fn app_info(shell: State<'_, Arc<AppShell>>) -> AppInfo {
    AppInfo {
        name: "Apilot".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        apilot_home: crate::config::apilot_home().display().to_string(),
        db_path: crate::config::db_path().display().to_string(),
        log_dir: crate::config::paths::log_dir().display().to_string(),
        started_at: shell.started_at(),
    }
}

#[tauri::command]
pub fn get_settings(app: tauri::AppHandle, shell: State<'_, Arc<AppShell>>) -> AppSettings {
    let mut settings = shell.settings().as_ref().clone();
    // 开机自启动的真实状态在操作系统里（注册表 / LaunchAgent / autostart 目录）：
    // 用户可能从任务管理器手动关掉了，这里以实际状态为准，免得界面显示「开着」实际没开。
    match app.autolaunch().is_enabled() {
        Ok(enabled) => settings.autostart_app = enabled,
        Err(e) => tracing::warn!("读取开机自启动状态失败: {e}"),
    }
    settings
}

#[tauri::command]
pub async fn update_settings(
    app: tauri::AppHandle,
    shell: State<'_, Arc<AppShell>>,
    settings: AppSettings,
) -> AppResult<AppSettings> {
    let next = settings.normalized();
    let before = shell.settings();

    // 开机自启动先落到系统里；失败就整次保存失败，不能界面显示已开、系统里却没有。
    if before.autostart_app != next.autostart_app {
        let manager = app.autolaunch();
        let result = if next.autostart_app {
            manager.enable()
        } else {
            manager.disable()
        };
        if let Err(e) = result {
            return Err(AppError::msg(format!("设置开机自启动失败: {e}")));
        }
    }

    let rebind = crate::gateway::server::needs_rebind(
        &before,
        &next,
        shell.gateway.status().running,
    );

    shell.update_settings(next.clone()).await?;

    // 托盘开关立即生效：打开就建图标、关掉就收走，不用重启应用。
    if before.close_to_tray != next.close_to_tray {
        crate::tray::sync(&app, next.close_to_tray);
    }

    // 接管策略 / 模型策略变了，已接管的客户端得按新策略重写一遍 —— 界面上没有第二个
    // 「接管」按钮（已接管的行显示的是「还原」），不在这里落地就等于没有补救手段。
    // 换地址那条走下面的 rebind → `serve_on`，不归这里。
    reapply_after_policy_change(shell.inner(), &before, &next).await;

    // 保留期改短了要立刻见效。后台清理 10 分钟才跑一次，用户改完马上看列表
    // 发现旧数据还在，只会以为这个设置没生效。
    if before.log_retention_days != next.log_retention_days {
        let shell = shell.inner().clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = shell.prune_history().await {
                tracing::warn!("按新保留期清理历史失败: {e}");
            }
        });
    }

    // 监听地址变了要真的换过去 —— 以前只是存下来，网关照旧跑在老地址上，
    // 表现为"改了端口没反应"。
    //
    // **放后台**：`stop()` 是优雅停机，会等在途请求跑完，一条长回答能挂几分钟，
    // 设置页不该为此卡住。失败会挂到网关状态上（`report_error`），界面上看得到。
    if rebind {
        let shell = shell.inner().clone();
        let gateway = shell.gateway.clone();
        let (host, port) = (before.bind_host().to_string(), before.listen_port);
        tauri::async_runtime::spawn(async move {
            if let Err(e) = gateway.rebind(shell, &host, port).await {
                tracing::warn!("换监听地址未生效: {e}");
            }
        });
    }

    Ok(next)
}

/// 只改全局模型策略。
///
/// 比让前端回传整个 `AppSettings` 稳妥：模型页不该、也不必覆盖监听端口、超时、
/// 缓存策略这些它不关心的字段 —— 整份回传会把别处刚改的设置一起冲掉。
#[tauri::command]
pub async fn set_model_policy(
    shell: State<'_, Arc<AppShell>>,
    policy: ModelPolicy,
) -> AppResult<ModelPolicy> {
    let before = shell.settings();
    let mut settings = before.as_ref().clone();
    settings.model_policy = policy.normalized();
    let saved = settings.model_policy.clone();
    shell.update_settings(settings.clone()).await?;
    // 模型名是要写进客户端配置的（`AppSettings::client_model`），改完同样要重写。
    reapply_after_policy_change(shell.inner(), &before, &settings).await;
    Ok(saved)
}

/// 策略改动后立刻把已接管的客户端配置重写一遍。
///
/// 抽成一处而不是散在两个命令里：`update_settings` 与 `set_model_policy` 都会改到
/// 决定"往客户端写什么"的字段，两处各写一遍必然漏一处 —— 而漏掉的表现是"改了策略
/// 客户端没反应"，用户完全无从判断是哪条路没接上。
///
/// 失败只记日志：客户端配置没跟上，不该让"保存设置"这个动作整个失败。
async fn reapply_after_policy_change(
    shell: &Arc<AppShell>,
    before: &AppSettings,
    after: &AppSettings,
) {
    if !clients::plan_inputs_differ(before, after) {
        return;
    }

    // 网关没在跑时传 `None`，由 `reapply_taken_over` 退回配置里存着的那份地址。
    let base_url = shell.gateway.base_url();
    match clients::reapply_taken_over(base_url.as_deref(), after) {
        Ok(changed) if !changed.is_empty() => {
            let names: Vec<&str> = changed.iter().map(|c| c.as_str()).collect();
            tracing::info!(clients = ?names, "策略已变更，重写了客户端配置");

            // Codex 的常驻 app-server 只在启动时读配置，不重启就还是老策略 ——
            // 与接管、换地址那两条路同样的理由（见 `takeover::codex_daemon`）。
            if changed.contains(&ClientId::Codex) {
                if let Some(note) = restart_codex_daemon(ClientId::Codex).await {
                    tracing::info!(%note, "已顺带重启 Codex 后台进程");
                }
            }
        }
        Ok(_) => {}
        Err(e) => tracing::warn!("策略变更后重写客户端配置失败: {e}"),
    }
}

/// 校验一段模型脚本，`Some(错因)` 表示用不了。
///
/// 界面上是**保存前**的即时校验：规则里的脚本写错了只会静默不生效，
/// 那种错用户很难自己发现。
#[tauri::command]
pub fn validate_model_script(source: String) -> Option<String> {
    crate::routing::model_script::validate(&source).err()
}

/// 校验一段请求 / 响应改写脚本。
///
/// 与模型脚本共用同一个 QuickJS 引擎与安全边界；这里只求值顶层，不真的跑一遍
/// 改写 —— 那需要一个具体的请求体，而用户还在编辑框里打字。
#[tauri::command]
pub fn validate_rewrite_script(source: String) -> Option<String> {
    crate::routing::rewrite_script::validate(&source).err()
}
