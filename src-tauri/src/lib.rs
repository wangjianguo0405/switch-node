mod commands;
mod config;
mod downloader;
mod error;
mod node_manager;
mod remote;
mod updater;

use chrono::Utc;
use log::info;
use std::sync::Mutex;
use tauri::{Emitter, Manager, State};

pub struct AppState {
    pub config: Mutex<config::AppConfig>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    init_logging();

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_single_instance::init(|_app, _args, _cwd| {
            // On second instance, focus the existing window
            info!("Second instance detected, focusing existing window");
        }))
        .setup(|app| {
            info!("🚀 switch-node starting up...");

            // Load config on startup
            let app_config = config::load_config()
                .unwrap_or_else(|e| {
                    info!("Could not load config: {}, using defaults", e);
                    config::default_config()
                });

            app.manage(AppState {
                config: Mutex::new(app_config),
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::set_config,
            commands::scan_local_versions,
            commands::fetch_remote_versions,
            commands::get_version_detail,
            commands::download_version,
            commands::switch_version,
            commands::get_active_version,
            commands::remove_version,
            commands::open_release_notes,
            commands::get_app_info,
            commands::detect_system_node,
            commands::get_path_status,
            commands::configure_path,
            commands::relaunch_as_admin,
            // Update commands
            check_update,
            download_and_install,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// Writes log lines to stderr (visible in `tauri dev`) and to
/// `<exe dir>/logs/switch-node.log`, so a GUI release build — which has no
/// console — still leaves something to diagnose a failed setup from.
fn init_logging() {
    let mut builder =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));

    let dir = config::logs_dir();
    let path = dir.join("switch-node.log");
    let rotated = dir.join("switch-node.previous.log");
    if std::fs::metadata(&path).map_or(false, |m| m.len() > 1_000_000) {
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(&path, &rotated);
    }

    match std::fs::create_dir_all(&dir)
        .and_then(|_| std::fs::OpenOptions::new().create(true).append(true).open(&path))
    {
        Ok(file) => {
            builder
                .target(env_logger::Target::Pipe(Box::new(LogTee(file))))
                .init();
            info!("Logging to {}", path.display());
        }
        Err(_) => {
            builder.init();
        }
    }
}

struct LogTee(std::fs::File);

impl std::io::Write for LogTee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        self.0.write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        self.0.flush()
    }
}

// ── Update commands ────────────────────────────────────────────

#[tauri::command]
async fn check_update(state: State<'_, AppState>) -> Result<updater::UpdateInfo, String> {
    let app_config = {
        let config = state.config.lock().map_err(|e| e.to_string())?;
        config.clone()
    };

    let info = updater::check_update(&app_config).await?;

    // Update last_check timestamp and save
    {
        let mut config = state.config.lock().map_err(|e| e.to_string())?;
        config.last_check = Some(Utc::now().to_rfc3339());
        config::save_config(&config).map_err(|e| e.to_string())?;
    }

    Ok(info)
}

#[tauri::command]
async fn download_and_install(
    app_handle: tauri::AppHandle,
    state: State<'_, AppState>,
    download_url: String,
    asset_name: String,
) -> Result<(), String> {
    let exe_dir = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .unwrap()
        .to_path_buf();

    let token = {
        let config = state.config.lock().map_err(|e| e.to_string())?;
        config.github_token.clone()
    };

    // ureq is blocking, and a synchronous command would run it on the main
    // thread — freezing the webview until the download finished.
    let progress_handle = app_handle.clone();
    tauri::async_runtime::spawn_blocking(move || {
        updater::download_and_install(
            &download_url,
            &asset_name,
            &exe_dir,
            token.as_deref(),
            |pct| {
                let _ = progress_handle.emit("update-progress", pct);
            },
        )
    })
    .await
    .map_err(|e| format!("Update task failed: {}", e))??;

    // Batch script launched — exit app
    app_handle.exit(0);
    Ok(())
}
