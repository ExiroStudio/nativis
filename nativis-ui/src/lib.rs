use anyhow::{Context, Result};
use nativis_core::{Thumbnail, WallpaperEntry};
use slint::{Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use tracing::info;

slint::include_modules!();

fn to_slint_image(thumb: Option<Thumbnail>) -> Image {
    match thumb {
        Some(t) => Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
            &t.rgba, t.width, t.height,
        )),
        None => Image::default(),
    }
}

fn to_slint_wallpaper(entry: WallpaperEntry) -> WallpaperData {
    WallpaperData {
        name: entry.name.into(),
        path: entry.path.into(),
        media_type: entry.media_type.into(),
        thumbnail: to_slint_image(entry.thumbnail),
    }
}

pub fn run_ui<F>(
    wallpapers: Vec<WallpaperEntry>,
    initial_status: Option<(String, bool)>,
    on_apply_wallpaper: F,
) -> Result<()>
where
    F: Fn(&str) -> std::result::Result<String, String> + Send + Sync + 'static,
{
    info!("Starting Nativis UI...");

    let app = AppWindow::new().context("failed to create UI window")?;
    app.set_app_version(env!("CARGO_PKG_VERSION").into());
    if let Some((msg, is_error)) = initial_status {
        app.set_status_message(msg.into());
        app.set_status_is_error(is_error);
    }
    let models: Vec<WallpaperData> = wallpapers.into_iter().map(to_slint_wallpaper).collect();
    app.set_wallpapers(ModelRc::new(VecModel::from(models)));

    let app_weak = app.as_weak();
    app.on_apply_wallpaper(move |target_path| {
        let outcome = on_apply_wallpaper(target_path.as_str());
        if let Some(ui) = app_weak.upgrade() {
            match outcome {
                Ok(msg) => {
                    ui.set_status_message(msg.into());
                    ui.set_status_is_error(false);
                }
                Err(err) => {
                    ui.set_status_message(err.into());
                    ui.set_status_is_error(true);
                }
            }
        }
    });

    app.run()
        .context("UI event loop has stopped due to an error.")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_complete_wallpaper_entry_to_slint_data() {
        let thumb = Thumbnail {
            width: 2,
            height: 2,
            rgba: vec![255; 16],
        };
        let entry = WallpaperEntry {
            name: "sample.png".into(),
            path: "/tmp/sample.png".into(),
            media_type: "image".into(),
            thumbnail: Some(thumb),
        };
        let slint_row = to_slint_wallpaper(entry);
        assert_eq!(slint_row.name.as_str(), "sample.png");
        assert_eq!(slint_row.path.as_str(), "/tmp/sample.png");
        assert_eq!(slint_row.media_type.as_str(), "image");
        assert_eq!(slint_row.thumbnail.size().width, 2);
        assert_eq!(slint_row.thumbnail.size().height, 2);
    }
}
