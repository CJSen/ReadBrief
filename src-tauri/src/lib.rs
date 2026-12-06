pub mod ai;
pub mod autostart;
pub mod commands;
pub mod config;
pub mod db;
pub mod error;
pub mod history;
pub mod logging;
pub mod native;
#[cfg(target_os = "macos")]
pub mod selection_mac;
pub mod shortcuts;
pub mod tray;
pub mod windows;

/// 从 Rust 结构体导出 TS 类型到 src/lib/config/generated.ts(P2-8 schema 单一权威)。
/// 运行方式: `cargo test -p readbrief export_types`
#[cfg(test)]
mod tests {
    use ts_rs::TS;

    #[test]
    fn export_types() {
        crate::config::ApiConfig::export_all().expect("导出 ApiConfig TS 类型失败");
        crate::config::PromptConfig::export_all().expect("导出 PromptConfig TS 类型失败");
        crate::config::ShortcutConfig::export_all().expect("导出 ShortcutConfig TS 类型失败");
        crate::config::AppConfig::export_all().expect("导出 AppConfig TS 类型失败");
    }
}

#[cfg(test)]
mod config_tests;
#[cfg(test)]
mod windows_tests;
#[cfg(test)]
mod history_tests;

use history::AppState;
use tauri::{Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_log::{Target, TargetKind};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(build_log_plugin())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        // 单实例:Windows 下双击桌面图标/开始菜单再次启动,OS 不会像 macOS 那样阻止第二进程,
        // 不强制则会起多个 ReadBrief。插件在主实例收到回调,把已运行实例的主窗口唤到前台。
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            let _ = crate::windows::show_main(app.clone());
        }))
        .invoke_handler(tauri::generate_handler![
            ai::ai_stream,
            ai::ai_test,
            ai::ai_list_models,
            commands::config_get,
            commands::config_save,
            commands::config_patch,
            commands::config_reset,
            commands::set_capture_paused,
            commands::export_data,
            commands::export_logs,
            commands::open_data_dir,
            commands::reveal_path,
            commands::autostart_status,
            commands::autostart_set,
            commands::get_app_arch,
            commands::get_platform,
            history::history_create,
            history::history_list,
            history::history_count,
            history::history_get,
            history::history_delete,
            history::history_toggle_favorite,
            history::history_clear,
            history::history_today_count,
            history::history_prune_count,
            history::history_prune,
            history::history_update_tags,
            history::history_update_summary,
            history::history_all_tags,
            history::history_create_tag,
            history::history_update_tag,
            history::history_delete_tag,
            shortcuts::shortcut_get_bindings,
            shortcuts::capture_read,
            shortcuts::float_mark_ready,
            shortcuts::clipboard_read_text,
            shortcuts::clipboard_write_text,
            shortcuts::accessibility_status,
            shortcuts::request_accessibility,
            shortcuts::screen_recording_status,
            shortcuts::request_screen_recording,
            tray::tray_refresh,
            windows::float_show,
            windows::float_hide,
            windows::float_toggle,
            windows::float_set_state,
            windows::float_drag_move,
            windows::float_regenerate,
            windows::open_settings,
            windows::open_settings_section,
            windows::open_privacy_settings,
            windows::show_main,
            windows::reveal_main_window,
            windows::hide_main,
        ]);

    #[cfg(target_os = "macos")]
    let builder = builder.setup(|app| {
        // Accessory 策略(LSUIElement 形态): 应用不拥有 Space、激活不触发 Space 归位,
        // key 面板在全屏 Space 上才能正常建立 IME 输入上下文(候选框跟随面板)。
        // 这是 Bob/Pot/Easydict 等全屏可用浮层应用的标准形态。
        // 见 audit/ime-fullscreen-space-diagnosis.md 方案 B。
        app.set_activation_policy(tauri::ActivationPolicy::Accessory);
        setup_app(app)?;
        windows::setup_window_handlers(app.handle());
        shortcuts::register_default_shortcut(app.handle())?;
        tray::setup_tray(app.handle())?;
        Ok(())
    });

    #[cfg(not(target_os = "macos"))]
    let builder = builder.setup(|app| {
        setup_app(app)?;
        windows::setup_window_handlers(app.handle());
        shortcuts::register_default_shortcut(app.handle())?;
        tray::setup_tray(app.handle())?;
        Ok(())
    });

    builder
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            // macOS:点击 Dock 图标 → 重新打开主窗口(窗口隐藏或销毁后均需恢复入口)
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                let _ = windows::show_main(app_handle.clone());
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app_handle, event);
        });
}

/// 初始化数据库:失败时弹可读错误弹窗并终止启动(而非静默 panic)
fn setup_app<R: tauri::Runtime>(app: &mut tauri::App<R>) -> Result<(), Box<dyn std::error::Error>> {
    // 按配置的 diagnostics 开关设置运行时日志级别(开=Debug 全量,关=仅 warn/error)
    let diagnostics = crate::config::load_config().diagnostics;
    apply_diagnostics_level(diagnostics);
    install_panic_hook();

    match db::open_connection() {
        Ok(conn) => {
            // 启动时按保留时长清理一次超期历史(收藏记录豁免;失败不阻断启动)
            let retention = crate::config::load_config().history_retention;
            if let Err(e) = history::prune_expired(&conn, &retention) {
                log::warn!("启动清理超期历史失败: {e}");
            }
            app.manage(AppState {
                db: std::sync::Arc::new(std::sync::Mutex::new(conn)),
            });
            // 启动对账:让系统自启动状态对齐配置意图,修复 Windows 手动升级后自启动丢失
            reconcile_autostart(app);
            Ok(())
        }
        Err(e) => {
            let msg = format!(
                "数据库初始化失败：{e}\n\n应用数据目录: {}\n\n若为目录权限问题，请检查该目录是否可写；若为数据库损坏，应用将自动重建。",
                db::app_data_dir().display()
            );
            app.dialog()
                .message(msg)
                .title("ReadBrief 启动失败")
                .kind(tauri_plugin_dialog::MessageDialogKind::Error)
                .blocking_show();
            Err(e.into())
        }
    }
}

/// 日志插件:Stdout(开发可见) + 文件落盘。日志与配置/数据库同目录
/// (~/Library/Application Support/ReadBrief/),「打开数据文件夹」一键可达。
///
/// 文件目标不用内置 `TargetKind::Folder`,而用自定义 `FileWriter`(见 logging.rs):
/// 内置目标启动时打开一次句柄并一直持有,用户运行中删掉 readbrief.log 后写入仍指向
/// 已 unlink 的 inode,文件再也不会重建。自定义写入器每次落盘前检查文件是否还在,
/// 失效即重开;轮转(5MB × 3)也由它接管。
/// 级别上限 Debug,实际输出由 apply_diagnostics_level 运行时控制。
fn build_log_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry> {
    let log_path = crate::db::app_data_dir().join("readbrief.log");
    // 用插件 re-export 的 fern,避免自己引入的版本与之不一致(TargetKind::Dispatch 要同一个类型)
    let file_target = tauri_plugin_log::fern::Dispatch::new().chain(Box::new(
        crate::logging::FileWriter::new(log_path),
    ) as Box<dyn std::io::Write + Send>);

    tauri_plugin_log::Builder::new()
        .targets([
            Target::new(TargetKind::Stdout),
            Target::new(TargetKind::Dispatch(file_target)),
        ])
        .level(log::LevelFilter::Debug)
        .format(|out, message, record| {
            out.finish(format_args!(
                // 毫秒级时间戳:取词/流式这类毫秒级优化必须能测出前后差异
                "[{}][{}][{}] {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                record.level(),
                record.target(),
                message
            ))
        })
        .build()
}

/// 运行时切换日志级别(诊断开关即时生效,无需重启):
/// 开 → Debug 全量;关 → 仅 warn/error(warn/error 始终落盘,崩溃类信息不丢)
pub fn apply_diagnostics_level(enabled: bool) {
    let level = if enabled {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Warn
    };
    log::set_max_level(level);
    // 启动/切换留痕。warn 级别:任何状态下都落盘 —— 用户导出的日志无论开关与否都带版本号,
    // 且开启动作本身(远程支持工作流:「打开开关再复现」)会在日志中留下明确起点。
    log::warn!(
        "ReadBrief v{} 诊断日志已{}",
        env!("CARGO_PKG_VERSION"),
        if enabled { "开启(Debug 全量)" } else { "关闭(仅 warn/error)" }
    );
}

/// panic 时把崩溃信息追加写入数据目录 crash.log(先调默认 hook 保留原有行为)
fn install_panic_hook() {
    let log_dir = crate::db::app_data_dir();
    let original = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        original(info);
        let line = format!("[{}] PANIC: {info}\n\n", chrono::Local::now().to_rfc3339());
        let _ = std::fs::create_dir_all(&log_dir);
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("crash.log"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    }));
}

/// 启动对账：让应用内「开机启动」开关与系统实际注册状态保持一致。
///
/// **权威方向：以系统为准。** 用户可能直接在主机的启动项设置里关掉（或打开）ReadBrief
/// —— macOS「系统设置 → 通用 → 登录项与扩展 → 允许在后台」、Windows「任务管理器 → 启动」
/// —— 那才是他的真实意愿，应用不能反过来把它改回去。因此：
///
/// - 系统里**完全没注册**、系统层**无用户禁用的痕迹**、而配置意图为开 → 按配置重建。
///   这是升级/清理导致的丢失，不是意愿：Windows 手动双击安装包升级时 NSIS 走
///   uninstall+reinstall，卸载脚本会删掉 `HKCU\...\CurrentVersion\Run\ReadBrief`，
///   而 `config.json` 默认保留；
/// - 其余任何不一致（macOS 上注册文件在却被打上 launchd 禁用位；Windows 上
///   `StartupApproved\Run` 记着禁用值）→ **尊重系统**，把真实状态回写配置并广播，
///   使设置页开关显示实情。
///
/// 唯一由应用主动改系统的入口，是用户在应用内显式拨动开关（`autostart_set`）。
fn reconcile_autostart<R: tauri::Runtime>(app: &tauri::App<R>) {
    use tauri_plugin_autostart::ManagerExt;
    let label = &app.package_info().name;
    let intended = crate::config::load_config().launch_on_start;

    let registered = match app.autolaunch().is_enabled() {
        Ok(v) => v,
        Err(e) => {
            log::warn!("读取自启动状态失败，跳过启动对账: {e}");
            return;
        }
    };
    // 系统层（macOS launchd 覆盖表 / Windows StartupApproved）里的禁用标记 = 用户在主机的
    // 启动项设置里关掉了。必须单独读：macOS 上 is_enabled() 仍为 true，只看它会误判「已开启」；
    // Windows 上 is_enabled() 会变 false，只看它又会把「用户禁用」误判成「注册丢失」。
    let disabled = crate::autostart::disabled_by_system(label);
    let effective = registered && !disabled;
    if effective == intended {
        return;
    }

    // 注册缺失 + 意图为开 + 系统层无禁用痕迹：按配置重建（升级/清理导致的丢失）。
    // 末项守卫不可省：Windows 上用户禁用启动项后 `Run` 值同样会消失（禁用信息改记在
    // `StartupApproved\Run`），只看 `registered` 会把「用户禁用」当成「注册丢失」写回去，
    // 等于撤销用户在任务管理器里的选择。
    if !registered && intended && !disabled {
        match app.autolaunch().enable() {
            Ok(()) => log::info!("自启动注册缺失（升级或清理所致），已按配置重建"),
            Err(e) => log::warn!("重建自启动注册失败: {e}"),
        }
        return;
    }

    // 系统设置里被改过：以系统为准回写配置（warn 级，任何日志配置下都落盘）
    match crate::config::update_with(|cfg| {
        cfg.launch_on_start = effective;
        Ok(())
    }) {
        Ok(cfg) => {
            log::warn!(
                "系统启动项设置已变化，应用内开关同步为{}",
                if effective { "开启" } else { "关闭" }
            );
            let _ = app.emit("config-changed", &cfg);
        }
        Err(e) => log::warn!("回写自启动配置失败: {e}"),
    }
}
