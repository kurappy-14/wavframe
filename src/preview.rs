use eframe::egui::{ColorImage, TextureHandle, TextureOptions, Ui};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Waiting(PathBuf),
    Loading,
    Ready(TextureHandle),
    Failed(String),
}

#[derive(Default)]
pub struct Preview {
    state: State,
    reader: Option<Receiver<Result<ColorImage, String>>>,
}

impl Preview {
    pub fn set_path(&mut self, path: Option<&Path>) {
        self.state = path.map_or(State::Empty, |path| State::Waiting(path.to_owned()));
    }

    pub fn show(&mut self, ui: &mut Ui) {
        if let Some(reader) = &self.reader {
            let result = match reader.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("画像の読み込みが中断されました。".into()))
                }
            };
            if let Some(result) = result {
                self.reader = None;
                // A replacement or removal while reading discards the older image.
                if matches!(self.state, State::Loading) {
                    self.state = match result {
                        Ok(image) => State::Ready(ui.ctx().load_texture(
                            "image-preview",
                            image,
                            TextureOptions::LINEAR,
                        )),
                        Err(error) => State::Failed(error),
                    };
                }
            }
        }
        if let (None, State::Waiting(path)) = (&self.reader, &self.state) {
            let path = path.clone();
            let (send, receive) = mpsc::channel();
            let ctx = ui.ctx().clone();
            match thread::Builder::new()
                .name("wavframe-preview".into())
                .spawn(move || {
                    let result = thumbnail(&path).map_err(|error| error.to_string());
                    let _ = send.send(result);
                    ctx.request_repaint();
                }) {
                Ok(_) => {
                    self.state = State::Loading;
                    self.reader = Some(receive);
                }
                Err(error) => self.state = State::Failed(error.to_string()),
            }
        }

        match &self.state {
            State::Empty => {}
            State::Waiting(_) | State::Loading => {
                ui.label("プレビューを読み込み中…");
            }
            State::Ready(texture) => {
                ui.image((texture.id(), texture.size_vec2()));
            }
            State::Failed(error) => {
                ui.label("画像のプレビューを表示できません。")
                    .on_hover_text(error);
            }
        }
    }
}

fn thumbnail(path: &Path) -> image::ImageResult<ColorImage> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if image.width() > 320 || image.height() > 180 {
        image = image.thumbnail(320, 180);
    }
    let rgba = image.to_rgba8();
    Ok(ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_image_previews_fit_without_upscaling() {
        let folder = tempfile::tempdir().unwrap();
        for (name, size, expected) in [
            ("small.png", [32, 20], [32, 20]),
            ("large.jpg", [640, 320], [320, 160]),
            ("wide.webp", [640, 240], [320, 120]),
        ] {
            let path = folder.path().join(name);
            image::RgbImage::from_pixel(size[0], size[1], image::Rgb([200, 50, 20]))
                .save(&path)
                .unwrap();
            assert_eq!(thumbnail(&path).unwrap().size, expected);
        }
    }
}
