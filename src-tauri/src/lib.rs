mod ball;
mod capture;
mod clip;
mod commands;
mod config;
mod everything;
mod icons;
mod ocr;
mod pathutil;
mod rec;
mod screen;
mod selftest;
mod single_instance;
mod tools;
mod watchdog;
mod topmost;
mod webicon;
mod window;

use config::{Config, WindowFrame};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

pub fn single_instance_guard() -> bool {
    single_instance::acquire_or_focus_existing()
}

fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if win.is_visible().unwrap_or(false) {
            let _ = win.hide();
        } else {
            let _ = win.show();
            let _ = win.set_focus();
            let _ = win.emit("focus-search", ());
        }
    }
}



pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    tools::on_hotkey_event(app, shortcut, event.state);
                })
                .build(),
        )
        .invoke_handler(tauri::generate_handler![
            commands::get_config,
            commands::save_config,
            commands::launch_item,
            commands::open_item_location,
            commands::copy_path,
            commands::add_paths,
            commands::get_icon,
            commands::fetch_web_meta,
            commands::read_clipboard_text,
            commands::clear_icon_cache,
            commands::everything_ready,
            commands::search_everything,
            commands::set_autostart,
            commands::register_hotkey,
            commands::set_always_on_top,
            commands::hide_window,
            commands::quit_app,
            commands::hide_popup,
            commands::start_dragging,
            commands::toggle_maximize,
            commands::pick_paths,
            commands::pick_json_path,
            commands::read_text_file,
            commands::pick_save_path,
            commands::export_config,
            commands::path_info,
            tools::run_tool_action,
            tools::get_tool_hotkeys,
            tools::get_failed_hotkeys,
            tools::set_tool_hotkey,
            tools::get_toast_msg,
            tools::get_pin_content,
            tools::close_pin,
            tools::pin_text_item,
            tools::pin_clip_item_image,
            tools::pin_resize,
            clip::clip_list,
            clip::clip_image_data,
            clip::clip_paste,
            clip::clip_toggle_pin,
            clip::clip_delete,
            clip::clip_clear,
            clip::clip_set_enabled,
            clip::clip_set_auto_paste,
            capture::get_shot_session,
            capture::get_shot_monitor_image,
            capture::shot_point_rects,
            capture::cancel_shot,
            capture::finish_shot,
            capture::get_result_image,
            capture::save_result_png,
            capture::copy_result_png,
            capture::pin_result_png,
            ocr::ocr_copy_text,
            rec::get_recbar_state,
            rec::rec_toggle_pause,
            rec::rec_stop_all,
            rec::get_recording_preview,
            rec::save_recording_gif,
            rec::export_recording_video,
            rec::copy_recording_gif_file,
        ])
        .setup(|app| {
            watchdog::start(app.handle().clone());
            if std::env::args().any(|a| a == "--self-test") {
                selftest::start(app.handle());
            }
            let cfg = Config::load();
            let settings = cfg.settings.clone();

            // 关闭按钮只隐藏到托盘；移动/缩放后自动保存窗口几何
            if let Some(win) = app.get_webview_window("main") {
                let hide_win = win.clone();
                let geom_win = win.clone();
                let last_save = std::sync::Arc::new(std::sync::Mutex::new(
                    std::time::Instant::now() - std::time::Duration::from_secs(2),
                ));
                win.on_window_event(move |event| match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        let _ = hide_win.hide();
                    }
                    tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                        let now = std::time::Instant::now();
                        let ok = last_save.lock().map(|mut t| {
                            if now.duration_since(*t) < std::time::Duration::from_millis(700) {
                                return false;
                            }
                            *t = now;
                            true
                        }).unwrap_or(false);
                        if !ok { return; }
                        let frame = window::CURRENT_FRAME.lock().map(|g| g.clone()).unwrap_or_default();
                        if !frame.edge.is_empty() || frame.collapsed { return; }
                        if let (Ok(pos), Ok(size)) = (geom_win.outer_position(), geom_win.outer_size()) {
                            let mut cfg = Config::load();
                            cfg.settings.window_frame.x = pos.x;
                            cfg.settings.window_frame.y = pos.y;
                            cfg.settings.window_frame.width = size.width;
                            cfg.settings.window_frame.height = size.height;
                            let _ = cfg.save();
                            window::update_frame(&cfg.settings.window_frame);
                        }
                    }
                    _ => {}
                });
                let _ = win.set_always_on_top(settings.always_on_top);
                let _ = window::apply_opacity(&win, settings.opacity);
                if settings.minimize_on_start && !settings.window_frame.edge.is_empty() {
                    let _ = win.hide();
                } else {
                    let _ = win.show();
                    let _ = win.set_focus();
                }
            }

            window::set_auto_dock(settings.auto_dock);
            let initial_frame: WindowFrame = settings.window_frame.clone();
            if config::config_path().exists() || !initial_frame.edge.is_empty() {
                let _ = window::apply_frame(app.handle(), &initial_frame);
            }
            window::start_dock_watcher(app.handle().clone());
            ball::start_ball(app.handle().clone());

            // 全局热键（统一注册到全局 handler 分发，避免修改热键后 register 无回调而失效）
            let _ = tools::sync_hotkeys(app.handle());

            // 剪贴板历史监听（默认开启，含图片与文件）
            clip::init(app.handle());

            // 系统托盘
            let show_i = MenuItemBuilder::with_id("show", "显示 / 隐藏主窗口").build(app)?;
            let shot_i = MenuItemBuilder::with_id("t_shot", "截图").build(app)?;
            let clip_i = MenuItemBuilder::with_id("t_clip", "剪贴板历史").build(app)?;
            let topmost_i = MenuItemBuilder::with_id("t_topmost", "置顶鼠标所在窗口").build(app)?;
            let settings_i = MenuItemBuilder::with_id("settings", "设置").build(app)?;
            let quit_i = MenuItemBuilder::with_id("quit", "退出程序").build(app)?;
            let menu = MenuBuilder::new(app)
                .items(&[&show_i, &shot_i, &clip_i, &topmost_i, &settings_i, &quit_i])
                .build()?;
            let tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().ok_or("缺少窗口图标")?.clone())
                .tooltip("瞬启")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "show" => toggle_main_window(app),
                    "t_shot" => tools::dispatch_action(app, "shot"),
                    "t_clip" => tools::dispatch_action(app, "clip"),
                    "t_topmost" => tools::dispatch_action(app, "topmost"),
                    "settings" => {
                        if let Some(win) = app.get_webview_window("main") {
                            let _ = win.show();
                            let _ = win.set_focus();
                            let _ = win.emit("open-settings", ());
                        }
                    }
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_main_window(tray.app_handle());
                    }
                })
                .build(app)?;
            app.manage(tray);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("瞬启启动失败");
}
