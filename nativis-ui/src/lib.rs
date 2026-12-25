use anyhow::{Context, Result};
use nativis_core::thumbnail::create_thumbnail;
use nativis_ipc::{send_command, IpcCommand, IpcResponse};
use slint::{Model, ModelRc, VecModel};
use std::path::PathBuf;
use tracing::{info, warn};

slint::include_modules!();

pub fn run_ui() -> Result<()> {
    info!("Starting Nativis UI...");

    let app = AppWindow::new().context("failed to create UI window")?;

    app.on_apply_wallpaper(move |target_path| {
        info!("UI requested to apply wallpaper: {}", target_path);
        let path_str = target_path.to_string();

        let cmd = IpcCommand::SetWallpaper {
            uri: path_str.clone(),
            monitor: None,
            scaling: None,
        };
        match send_command(&cmd) {
            Ok(IpcResponse::Ok { message }) => {
                info!("Daemon applied wallpaper: {}", message);
            }
            Ok(IpcResponse::Error { message }) => {
                warn!("Daemon reported error applying wallpaper: {}", message);
            }
            Ok(other) => {
                info!("Daemon response: {:?}", other);
            }
            Err(e) => {
                warn!(
                    "Could not reach daemon via IPC ({}). Engine may be offline.",
                    e
                );
            }
        }
    });
    load_thumbnails(&app);
    app.run()
        .context("UI event loop has stopped due to an error.")?;
    Ok(())
}

fn load_thumbnails(app: &AppWindow) {
    let items: Vec<WallpaperData> = app.get_wallpapers().iter().collect();
    let paths: Vec<PathBuf> = items
        .iter()
        .map(|w| PathBuf::from(w.path.as_str()))
        .collect();
    app.set_wallpapers(ModelRc::new(VecModel::from(items)));

    let weak = app.as_weak();
    std::thread::spawn(move || {
        for (i, path) in paths.into_iter().enumerate() {
            let t = match create_thumbnail(&path) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("thumbnail {} gagal: {e}", path.display());
                    continue;
                }
            };

            let _ = weak.upgrade_in_event_loop(move |app| {
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &t.rgba, t.width, t.height,
                );
                let model = app.get_wallpapers();
                if let Some(mut row) = model.row_data(i) {
                    row.thumbnail = slint::Image::from_rgba8(buffer);
                    model.set_row_data(i, row);
                }
            });
        }
    });
}
