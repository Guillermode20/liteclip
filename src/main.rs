//! LiteClip - Application Entry Point
//!
//! This is the main entry point for LiteClip. The application runs as a
//! background process with system tray integration, providing screen recording
//! with replay buffer functionality.
//!
//! # Architecture
//!
//! The entry point performs the following initialization sequence:
//!
//! 1. Initialize FFmpeg libraries
//! 2. Set up logging via tracing
//! 3. Load configuration
//! 4. Initialize application state and recording pipeline
//! 5. Spawn platform thread for hotkeys and tray
//! 6. Enter main event loop
//!
//! # Threading Model
//!
//! - **Main Thread**: Tokio runtime drives the tray/hotkey event loop and config I/O.
//!   Pipeline start/stop/health runs on the **blocking thread pool** via
//!   `tokio::task::spawn_blocking` so encoder thread joins do not block async workers.
//! - **Platform Thread**: Platform-specific message loop for hotkeys and tray
//! - **Capture Thread**: Frame acquisition (spawned by pipeline)
//! - **Encode Thread**: Video/audio encoding (spawned by pipeline)
//!
//! # Exit Handling
//!
//! The application supports graceful shutdown via:
//! - Ctrl+C signal
//! - Tray menu "Exit" option
//! - Tray menu "Restart" option (spawns new instance)
//!
//! A 2-second watchdog ensures cleanup doesn't hang indefinitely.

// Hide console window on Windows in release, but keep console in debug so logs are visible.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::{Context, Result};
use liteclip::{
    app::AppState,
    config::{Config, HotkeyConfig},
    detection::GameDetector,
};
use std::env;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x01000000;

const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

/// Run a fallible synchronous operation on `AppState` without blocking Tokio worker threads.
async fn app_state_blocking_try<T, F>(app_state: &Arc<Mutex<AppState>>, f: F) -> Result<T>
where
    F: FnOnce(&mut AppState) -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let arc = Arc::clone(app_state);
    tokio::task::spawn_blocking(move || {
        let mut g = arc
            .lock()
            .map_err(|e| anyhow::anyhow!("AppState mutex poisoned: {e}"))?;
        f(&mut g)
    })
    .await
    .map_err(|e| anyhow::anyhow!("AppState blocking task join error: {e}"))?
}

/// Run an infallible synchronous operation on `AppState` on the blocking pool.
async fn app_state_blocking<T, F>(app_state: &Arc<Mutex<AppState>>, f: F) -> Result<T>
where
    F: FnOnce(&mut AppState) -> T + Send + 'static,
    T: Send + 'static,
{
    let arc = Arc::clone(app_state);
    tokio::task::spawn_blocking(move || {
        let mut g = arc
            .lock()
            .map_err(|e| anyhow::anyhow!("AppState mutex poisoned: {e}"))?;
        Ok(f(&mut g))
    })
    .await
    .map_err(|e| anyhow::anyhow!("AppState blocking task join error: {e}"))?
}

/// Application entry point.
#[tokio::main]
async fn main() -> Result<()> {
    // Initialize FFmpeg (SDK backend: linked libav; validate runtime availability)
    liteclip::encode::init_ffmpeg()
        .map_err(anyhow::Error::from)
        .context("Failed to initialize FFmpeg")?;
    liteclip::ffmpeg_backend::validate_runtime()
        .map_err(|e| anyhow::anyhow!("{}", e))
        .context("FFmpeg runtime validation failed")?;

    liteclip::output::saver::log_save_memory("app_start", None, None);

    // Windows-specific Vulkan environment setup
    #[cfg(windows)]
    {
        std::env::set_var("VK_LOADER_DEBUG", "none");
        std::env::set_var("DISABLE_LAYER_AMD_SWITCHABLE_GRAPHICS_1", "1");
        std::env::set_var("DISABLE_VULKAN_OBS_CAPTURE", "1");
        std::env::set_var("VK_LAYER_PATH", "");
    }

    // Initialize error/crash log file and panic hook
    let config_dir = liteclip::paths::AppDirs::liteclip()
        .map(|d| d.config_dir)
        .unwrap_or_else(|_| {
            // Fallback: use XDG config home on Linux, APPDATA on Windows
            #[cfg(windows)]
            {
                std::path::PathBuf::from(
                    std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string()),
                )
                .join("liteclip")
            }
            #[cfg(not(windows))]
            {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
                std::path::PathBuf::from(home).join(".config").join("liteclip")
            }
        });
    let (log_guard, file_log_layer) = liteclip::error_log::init_error_log_shared(&config_dir);

    // Initialize compact logger with filters to suppress noisy dependencies
    let filter = tracing_subscriber::filter::EnvFilter::new("info,wgpu=warn,naga=warn");

    tracing_subscriber::fmt()
        .compact()
        .with_target(false)
        .without_time()
        .with_level(true)
        .with_env_filter(filter)
        .finish()
        .with(file_log_layer)
        .init();

    // Windows: Create a job object for child process management
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;

        unsafe {
            if let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) {
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags =
                    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
                let _ = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const _,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                let _ = AssignProcessToJobObject(job, GetCurrentProcess());
                let _ = job;
            } else {
                warn!("Failed to create Job Object. Child processes won't be grouped.");
            }
        }
    }

    let version = env!("CARGO_PKG_VERSION");
    println!("LiteClip v{}", version);
    info!("LiteClip {} starting", version);

    // Load configuration
    let config = match Config::load().await {
        Ok(cfg) => {
            let config_path = Config::config_path()?;
            info!("Loaded config: {:?}", config_path);
            cfg
        }
        Err(e) => {
            warn!("Failed to load config: {}. Using defaults.", e);
            Config::default()
        }
    };

    let mut config = config;
    config.validate();

    info!(
        "Config: {}s @ {} Mbps, {} FPS, encoder={:?}, preset={:?}, rc={:?}, replay-est={} MB, buffer-cap={} MB",
        config.general.replay_duration_secs,
        config.video.bitrate_mbps,
        config.video.framerate,
        config.video.encoder,
        config.video.quality_preset,
        config.video.rate_control,
        config.estimated_replay_storage_mb(),
        config.effective_replay_memory_limit_mb()
    );

    // Apply auto-start (Windows registry or XDG autostart)
    match liteclip::platform::autostart::set_autostart(config.general.auto_start_with_windows) {
        Ok(()) => info!(
            "Auto-start set to {}",
            config.general.auto_start_with_windows
        ),
        Err(e) => warn!("Failed to configure auto-start: {}", e),
    }
    if config.general.auto_detect_game {
        info!("Game detection enabled");
    }

    if !config.general.start_minimised {
        info!("LiteClip is running in the system tray");
        info!("Right-click the tray icon to access settings");
    } else {
        info!("Started minimized to system tray");
    }

    // Initialize application state
    let app_state = Arc::new(Mutex::new(AppState::new(config.clone())?));

    // Initialize game detector if enabled
    let game_detector = if config.general.auto_detect_game {
        let detector = GameDetector::new();
        detector.start();
        info!("Game detector started");
        Some(Arc::new(detector))
    } else {
        None
    };

    // Start the platform message loop for hotkeys and tray
    let hotkey_config = HotkeyConfig::from(&config);
    info!("Spawning platform thread...");
    let (platform_handle, event_rx) = liteclip::platform::spawn_platform_thread(hotkey_config)?;
    info!("Platform thread spawned, handle created");
    let platform_handle = Arc::new(platform_handle);

    info!(
        "Hotkeys: save={} toggle={} (Ctrl+C exits)",
        config.hotkeys.save_clip, config.hotkeys.toggle_recording
    );

    // Convert the crossbeam receiver to a tokio-compatible channel
    let (tokio_tx, mut tokio_rx) = tokio::sync::mpsc::channel::<liteclip::platform::AppEvent>(100);

    // Persist config asynchronously with debounce
    let (config_save_tx, mut config_save_rx) = tokio::sync::mpsc::unbounded_channel::<Config>();
    let config_save_task = tokio::spawn(async move {
        while let Some(mut latest_cfg) = config_save_rx.recv().await {
            loop {
                match tokio::time::timeout(CONFIG_SAVE_DEBOUNCE, config_save_rx.recv()).await {
                    Ok(Some(newer_cfg)) => {
                        latest_cfg = newer_cfg;
                    }
                    Ok(None) => {
                        if let Err(e) = latest_cfg.save().await {
                            error!(
                                "Failed to persist configuration during shutdown drain: {}",
                                e
                            );
                        }
                        return;
                    }
                    Err(_) => break,
                }
            }

            if let Err(e) = latest_cfg.save().await {
                error!("Failed to persist configuration: {}", e);
            }
        }
    });

    // Bridge: crossbeam events -> tokio
    let tokio_tx_bridge = tokio_tx.clone();
    let event_bridge_handle = std::thread::spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            while let Ok(event) = event_rx.recv() {
                if tokio_tx_bridge.blocking_send(event).is_err() {
                    break;
                }
            }
        }));
        if let Err(e) = result {
            error!("Event bridge panicked: {:?}", e);
        }
    });

    // Start recording
    match app_state_blocking_try(&app_state, |s| s.start_recording()).await {
        Ok(()) => {
            let _ = platform_handle.update_recording_state(true);
        }
        Err(e) => error!("Failed to start recording: {}", e),
    }

    let mut should_restart = false;
    let save_in_progress = Arc::new(AtomicBool::new(false));
    let mut pipeline_health_interval =
        tokio::time::interval(tokio::time::Duration::from_millis(2500));
    pipeline_health_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Main event loop
    loop {
        tokio::select! {
            event = tokio_rx.recv() => {
                let Some(event) = event else {
                    info!("Event channel closed");
                    break;
                };
                match event {
                    liteclip::platform::AppEvent::Hotkey(action) => {
                        match action {
                            liteclip::platform::HotkeyAction::SaveClip => {
                                info!("Hotkey: save clip");
                                spawn_save_clip_task(
                                    &app_state,
                                    &platform_handle,
                                    &save_in_progress,
                                    &game_detector,
                                )
                                .await;
                            }
                            liteclip::platform::HotkeyAction::ToggleRecording => {
                                info!("Hotkey: toggle recording");
                                match app_state_blocking_try(&app_state, |s| {
                                    if s.is_recording() {
                                        s.stop_recording().map(|_| false)
                                    } else {
                                        s.start_recording().map(|_| true)
                                    }
                                })
                                .await
                                {
                                    Ok(false) => {
                                        let _ = platform_handle.update_recording_state(false);
                                    }
                                    Ok(true) => {
                                        let _ = platform_handle.update_recording_state(true);
                                    }
                                    Err(e) => {
                                        error!("Failed to toggle recording: {}", e);
                                    }
                                }
                            }
                            liteclip::platform::HotkeyAction::OpenGallery => {
                                info!("Hotkey: open gallery");
                                open_gallery(&tokio_tx, &config);
                            }
                        }
                    }
                    liteclip::platform::AppEvent::Tray(tray_event) => {
                        match tray_event {
                            liteclip::platform::TrayEvent::SaveClip => {
                                info!("Tray: Save Clip selected");
                                spawn_save_clip_task(
                                    &app_state,
                                    &platform_handle,
                                    &save_in_progress,
                                    &game_detector,
                                )
                                .await;
                            }
                            liteclip::platform::TrayEvent::Exit => {
                                info!("Tray: Exit selected");
                                break;
                            }
                            liteclip::platform::TrayEvent::Restart => {
                                info!("Tray: Restart selected");
                                should_restart = true;
                                break;
                            }
                            liteclip::platform::TrayEvent::OpenSettings => {
                                info!("Tray: Open Settings selected");
                                match app_state_blocking(&app_state, |s| {
                                    s.level_monitor().clone()
                                })
                                .await
                                {
                                    Ok(level_monitor) => {
                                        liteclip::gui::show_settings_gui(
                                            tokio_tx.clone(),
                                            Some(level_monitor),
                                            config.clone(),
                                            log_guard.clone(),
                                        );
                                    }
                                    Err(e) => error!("Failed to read app state for settings: {}", e),
                                }
                            }
                            liteclip::platform::TrayEvent::OpenGallery => {
                                info!("Tray: Open Gallery selected");
                                open_gallery(&tokio_tx, &config);
                            }
                            _ => {}
                        }
                    }
                    liteclip::platform::AppEvent::Quit => {
                        info!("Quit signal received");
                        break;
                    }
                    liteclip::platform::AppEvent::Restart => {
                        info!("Restart signal received");
                        should_restart = true;
                        break;
                    }
                    liteclip::platform::AppEvent::ConfigUpdated(new_config) => {
                        info!("ConfigUpdated event received from settings GUI");
                        let cfg = (*new_config).clone();
                        let cfg_for_apply = cfg.clone();
                        match app_state_blocking_try(&app_state, move |s| {
                            let needs_hotkey_reregister = s.apply_config(cfg_for_apply)?;
                            Ok(needs_hotkey_reregister)
                        })
                        .await
                        {
                            Ok(needs_hotkey_reregister) => {
                                if needs_hotkey_reregister {
                                    match app_state_blocking(&app_state, |s| {
                                        HotkeyConfig::from(s.config())
                                    })
                                    .await
                                    {
                                        Ok(hk) => {
                                            if let Err(e) =
                                                platform_handle.re_register_hotkeys(hk)
                                            {
                                                error!("Failed to re-register hotkeys: {}", e);
                                            }
                                        }
                                        Err(e) => error!("Failed to read hotkey config: {}", e),
                                    }
                                }
                                let _ = platform_handle.update_recording_state(true);
                                config = cfg;
                                if let Err(e) = config_save_tx.send(config.clone()) {
                                    error!("Failed to queue config persistence: {}", e);
                                }
                            }
                            Err(e) => {
                                error!("Failed to apply config: {}", e);
                            }
                        }
                    }
                }
            }

            _ = pipeline_health_interval.tick() => {
                match app_state_blocking_try(&app_state, |s| s.enforce_pipeline_health())
                    .await
                {
                    Ok(Some(reason)) => {
                        error!("Recording stopped due to fatal pipeline error: {}", reason);
                        let _ = platform_handle.update_recording_state(false);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        error!("Failed to enforce pipeline health: {}", e);
                    }
                }
            }

            // Handle Ctrl+C
            _ = tokio::signal::ctrl_c() => {
                info!("Ctrl+C received");
                break;
            }
        }
    }

    // Cleanup
    info!("Shutting down (should_restart={})", should_restart);

    info!("Stopping platform thread (quit signal)...");
    if let Err(e) = platform_handle.quit() {
        warn!("Failed to send quit to platform thread: {}", e);
    }

    // Watchdog: force-exit if cleanup hangs beyond 2 seconds total.
    let (shutdown_done_tx, shutdown_done_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        if shutdown_done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .is_err()
        {
            error!("Shutdown timed out after 2s - forcing exit");
            std::process::exit(0);
        }
    });

    info!("Stopping recording pipeline...");
    match app_state_blocking_try(&app_state, |s| s.stop_recording()).await {
        Ok(()) => info!("Recording pipeline stopped"),
        Err(e) => warn!("Error stopping recording: {}", e),
    }

    // Wait for platform thread
    platform_handle.join().ok();

    drop(tokio_tx);

    drop(config_save_tx);
    if let Err(e) = config_save_task.await {
        warn!("Config persistence task join error: {}", e);
    }

    let _ = event_bridge_handle.join();
    info!("Event bridge thread joined");

    liteclip::gui::shutdown_gui();

    let _ = shutdown_done_tx.send(());
    info!("LiteClip stopped");

    // For restart: spawn the new process after everything else is cleaned up
    if should_restart {
        info!("Spawning new instance for restart...");
        match std::env::current_exe() {
            Ok(current_exe) => {
                let args: Vec<String> = std::env::args().skip(1).collect();

                #[cfg(windows)]
                let mut cmd = std::process::Command::new(&current_exe);
                #[cfg(windows)]
                cmd.args(&args).creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB);

                #[cfg(not(windows))]
                let mut cmd = std::process::Command::new(&current_exe);
                #[cfg(not(windows))]
                cmd.args(&args);

                match cmd.spawn() {
                    Ok(_) => info!("New instance spawned successfully"),
                    Err(e) => error!("Failed to spawn new instance: {}", e),
                }
            }
            Err(e) => error!("Failed to get current executable path for restart: {}", e),
        }
    }

    std::process::exit(0);
}

async fn spawn_save_clip_task(
    app_state: &Arc<Mutex<AppState>>,
    _platform_handle: &Arc<liteclip::platform::PlatformHandle>,
    save_in_progress: &Arc<AtomicBool>,
    game_detector: &Option<Arc<GameDetector>>,
) {
    if save_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        info!("Save request ignored: clip save already in progress");
        return;
    }

    let save_ctx = app_state_blocking(app_state, |s| s.save_context()).await;
    let (config, buffer) = match save_ctx {
        Ok(x) => x,
        Err(e) => {
            error!("Failed to read app state for clip save: {}", e);
            save_in_progress.store(false, Ordering::Release);
            return;
        }
    };
    let save_in_progress_clone = save_in_progress.clone();

    let game_name = game_detector.as_ref().and_then(|d| {
        let app = d.get_detected_app();
        if app.is_game {
            Some(app.folder_name)
        } else {
            None
        }
    });

    tokio::spawn(async move {
        let result =
            liteclip::app::ClipManager::save_clip(&config, &buffer, game_name.as_deref(), None)
                .await;

        match result {
            Ok(path) => {
                info!("Clip saved: {:?}", path);
                let filename = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "clip".to_string());
                liteclip::gui::show_toast(
                    liteclip::gui::ToastKind::Success,
                    format!("Clip saved: {}", filename),
                );
            }
            Err(e) => {
                error!("Failed to save clip: {:#}", e);
                liteclip::gui::show_toast(
                    liteclip::gui::ToastKind::Error,
                    format!("Failed to save clip: {}", e),
                );
            }
        }

        save_in_progress_clone.store(false, Ordering::Release);
    });
}

/// Open the gallery window, if the ffmpeg feature is available.
fn open_gallery(tokio_tx: &tokio::sync::mpsc::Sender<liteclip::platform::AppEvent>, config: &Config) {
    #[cfg(feature = "ffmpeg")]
    {
        liteclip::gui::show_gallery_gui(tokio_tx.clone(), config.clone());
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = (tokio_tx, config);
        warn!("Gallery requires the ffmpeg feature to be enabled");
    }
}
