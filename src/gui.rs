use crate::preview::Preview;
use eframe::egui::{
    self, Button, Context, Id, Modal, RichText, ScrollArea, Sense, Ui, ViewportCommand,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use wavframe::job::{
    self, Container, Decision, EncoderStatus, Mode, Outcome, Progress, Question, Report, Request,
    VideoEncoding, AUDIO_EXTENSIONS, IMAGE_EXTENSIONS,
};
use wavframe::Error;

pub fn install_fonts(ctx: &Context) {
    let mut candidates = Vec::new();
    if let Some(root) = std::env::var_os("WINDIR") {
        let fonts = PathBuf::from(root).join("Fonts");
        candidates
            .extend(["meiryo.ttc", "YuGothM.ttc", "msgothic.ttc"].map(|name| fonts.join(name)));
    }
    if let Some(data) = candidates
        .into_iter()
        .find_map(|path| std::fs::read(path).ok())
    {
        let mut fonts = egui::FontDefinitions::default();
        let name = "windows-japanese".to_owned();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(egui::FontData::from_owned(data)));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        ctx.set_fonts(fonts);
    }
}

enum Message {
    Progress(Progress),
    Ask(Question, mpsc::Sender<Decision>),
    Finished(Result<Report, Error>),
}

struct WavDrag(usize);

struct Worker {
    messages: mpsc::Receiver<Message>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(request: Request, ctx: Context) -> std::io::Result<Self> {
        let (send, messages) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let token = Arc::clone(&cancel);
        let thread = thread::Builder::new()
            .name("wavframe-job".into())
            .spawn(move || {
                let result = job::run(
                    request,
                    &token,
                    |progress| {
                        let _ = send.send(Message::Progress(progress));
                        ctx.request_repaint();
                    },
                    |question| {
                        let (reply, receive) = mpsc::channel();
                        if send.send(Message::Ask(question, reply)).is_err() {
                            return Decision::Stop;
                        }
                        ctx.request_repaint();
                        while !token.load(Ordering::Relaxed) {
                            match receive.recv_timeout(Duration::from_millis(50)) {
                                Ok(answer) => return answer,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                        Decision::Stop
                    },
                );
                let _ = send.send(Message::Finished(result));
                ctx.request_repaint();
            })?;
        Ok(Self {
            messages,
            cancel,
            thread: Some(thread),
        })
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
pub struct App {
    mode: Mode,
    container: Container,
    video_encoding: VideoEncoding,
    waves: Vec<PathBuf>,
    selected: Option<usize>,
    image: Option<PathBuf>,
    preview: Preview,
    output_folder: String,
    manual_folder: bool,
    notices: Vec<String>,
    worker: Option<Worker>,
    pending: Option<(Question, mpsc::Sender<Decision>)>,
    progress: Option<Progress>,
    report: Option<Report>,
    error: Option<Error>,
    close_after_work: bool,
}

impl App {
    fn reset_result(&mut self) {
        self.error = None;
        self.report = None;
        self.progress = None;
    }

    fn use_wave_folder(&mut self) {
        self.manual_folder = false;
        self.output_folder = self
            .waves
            .first()
            .and_then(|path| path.parent())
            .map(|folder| folder.display().to_string())
            .unwrap_or_default();
        self.reset_result();
    }

    fn remove_waves(&mut self, range: std::ops::Range<usize>) {
        self.waves.drain(range);
        self.selected = None;
        self.notices.clear();
        // Reordering alone must not redirect output. Keep the automatic folder
        // until its last input is removed.
        if !self.manual_folder
            && !self
                .waves
                .iter()
                .any(|wave| wave.parent() == Some(Path::new(&self.output_folder)))
        {
            self.use_wave_folder();
        } else {
            self.reset_result();
        }
    }

    fn add(&mut self, paths: Vec<PathBuf>) {
        self.notices.clear();
        let mut images = Vec::new();
        let previous_count = self.waves.len();
        for path in paths {
            if job::is_audio(&path) {
                self.waves.push(path);
            } else if job::is_image(&path) {
                images.push(path);
            } else {
                self.notices
                    .push(format!("非対応の入力形式です：{}", path.display()));
            }
        }
        let added_waves = self.waves.len() != previous_count;
        if added_waves && !self.manual_folder && self.output_folder.trim().is_empty() {
            self.use_wave_folder();
        } else if added_waves || images.len() == 1 {
            self.reset_result();
        }
        match images.len() {
            1 => {
                self.image = images.pop();
                self.preview.set_path(self.image.as_deref());
            }
            n if n > 1 => self
                .notices
                .push("画像は1枚ずつ追加してください。現在の画像はそのままです。".into()),
            _ => {}
        }
    }

    fn start(&mut self, ctx: &Context) {
        let request = Request {
            mode: self.mode,
            waves: self.waves.clone(),
            image: self.image.clone(),
            folder: PathBuf::from(self.output_folder.trim()),
            container: self.container,
            video_encoding: self.video_encoding,
        };
        self.notices.clear();
        self.reset_result();
        if let Err(error) = request.validate() {
            self.error = Some(error);
            return;
        }
        match Worker::start(request, ctx.clone()) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => {
                self.error = Some(Error {
                    message: "バックグラウンド処理を開始できません。".into(),
                    diagnostic: error.to_string(),
                })
            }
        }
    }

    fn receive(&mut self, ctx: &Context) {
        let Some(worker) = &self.worker else { return };
        ctx.request_repaint_after(Duration::from_millis(150));
        loop {
            match worker.messages.try_recv() {
                Ok(Message::Progress(progress)) => self.progress = Some(progress),
                Ok(Message::Ask(question, reply)) => {
                    if worker.cancel.load(Ordering::Relaxed) {
                        let _ = reply.send(Decision::Stop);
                    } else {
                        self.pending = Some((question, reply));
                    }
                }
                Ok(Message::Finished(result)) => {
                    match result {
                        Ok(report) => self.report = Some(report),
                        Err(error) => self.error = Some(error),
                    }
                    self.worker = None;
                    self.pending = None;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some(Error {
                        message: "バックグラウンド処理が予期せず終了しました。".into(),
                        diagnostic: String::new(),
                    });
                    self.worker = None;
                    self.pending = None;
                    break;
                }
            }
        }
    }

    fn inputs(&mut self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            for mode in [Mode::Merge, Mode::Video, Mode::Batch] {
                if ui.radio_value(&mut self.mode, mode, mode.label()).changed() {
                    self.reset_result();
                }
            }
        });
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("音声一覧（{}本）", self.waves.len()));
            if ui.button("音声を追加…").clicked() {
                if let Some(paths) = rfd::FileDialog::new()
                    .add_filter("WAV / MP3", AUDIO_EXTENSIONS)
                    .pick_files()
                {
                    self.add(paths);
                }
            }
            if let Some(index) = self.selected {
                if ui.add_enabled(index > 0, Button::new("上へ")).clicked() {
                    self.waves.swap(index, index - 1);
                    self.selected = Some(index - 1);
                    self.reset_result();
                }
                if ui
                    .add_enabled(index + 1 < self.waves.len(), Button::new("下へ"))
                    .clicked()
                {
                    self.waves.swap(index, index + 1);
                    self.selected = Some(index + 1);
                    self.reset_result();
                }
                if ui.button("一覧から削除").clicked() {
                    let index = self.selected.expect("selected audio");
                    self.remove_waves(index..index + 1);
                }
            }
            if ui
                .add_enabled(!self.waves.is_empty(), Button::new("音声一覧をすべて削除"))
                .on_hover_text("一覧から取り除きます。元のファイルは削除しません。")
                .clicked()
            {
                self.remove_waves(0..self.waves.len());
            }
        });
        if self.waves.len() > 1 {
            ui.small("行をドラッグして並べ替え");
        }
        self.wave_list(ui);
        if self.mode.uses_image() {
            ui.horizontal_wrapped(|ui| {
                ui.strong("静止画");
                if ui.button("画像を選択・差し替え…").clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("PNG / JPEG / WebP", IMAGE_EXTENSIONS)
                        .pick_file()
                    {
                        self.add(vec![path]);
                    }
                }
                if self.image.is_some() && ui.button("画像を外す").clicked() {
                    self.image = None;
                    self.preview.set_path(None);
                    self.reset_result();
                }
            });
            if let Some(image) = &self.image {
                ui.label(image.display().to_string());
                self.preview.show(ui);
            } else {
                ui.label("PNG・JPEG・WebP画像を1枚選ぶか、ドロップしてください。");
            }
        } else if let Some(image) = &self.image {
            ui.label(format!(
                "設定済みの静止画（動画モードで使用）：{}",
                image.display()
            ));
        }
        ui.horizontal(|ui| {
            ui.strong("出力フォルダ");
            let width = (ui.available_width() - 135.0).max(120.0);
            if ui
                .add(egui::TextEdit::singleline(&mut self.output_folder).desired_width(width))
                .changed()
            {
                self.manual_folder = !self.output_folder.trim().is_empty();
                self.reset_result();
            }
            if ui.button("参照…").clicked() {
                let dialog = rfd::FileDialog::new();
                let dialog = if Path::new(&self.output_folder).is_dir() {
                    dialog.set_directory(&self.output_folder)
                } else {
                    dialog
                };
                if let Some(path) = dialog.pick_folder() {
                    self.output_folder = path.display().to_string();
                    self.manual_folder = true;
                    self.reset_result();
                }
            }
            if ui
                .button("自動")
                .on_hover_text("一覧の先頭の音声と同じフォルダに戻す")
                .clicked()
            {
                self.use_wave_folder();
            }
        });
        if self.mode.uses_image() {
            let previous = (self.container, self.video_encoding);
            ui.horizontal(|ui| {
                ui.strong("動画形式");
                ui.radio_value(&mut self.container, Container::Mov, "MOV");
                ui.radio_value(&mut self.container, Container::Mkv, "MKV");
            });
            ui.horizontal_wrapped(|ui| {
                ui.strong("映像エンコード");
                egui::ComboBox::from_id_salt("video_encoding")
                    .selected_text(self.video_encoding.label())
                    .show_ui(ui, |ui| {
                        for mode in [
                            VideoEncoding::CpuStandard,
                            VideoEncoding::CpuFast,
                            VideoEncoding::GpuAuto,
                            VideoEncoding::Nvidia,
                            VideoEncoding::Amd,
                            VideoEncoding::Intel,
                            VideoEncoding::MediaFoundation,
                        ] {
                            ui.selectable_value(&mut self.video_encoding, mode, mode.label());
                        }
                    });
            });
            if previous != (self.container, self.video_encoding) {
                self.reset_result();
            }
        }
    }

    fn wave_list(&mut self, ui: &mut Ui) {
        let mut drop = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ScrollArea::vertical()
                .id_salt("waves")
                .max_height(155.0)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if self.waves.is_empty() {
                        ui.label("ここにエクスプローラーからWAV・MP3をドロップできます。");
                    }
                    let pointer = ui.input(|input| input.pointer.interact_pos());
                    for (index, path) in self.waves.iter().enumerate() {
                        let row = ui
                            .add(
                                Button::new(format!("{}. {}", index + 1, path.display()))
                                    .selected(self.selected == Some(index))
                                    .sense(Sense::click_and_drag())
                                    .truncate()
                                    .frame(false)
                                    .min_size(egui::vec2(ui.available_width(), 0.0)),
                            )
                            .on_hover_text(path.display().to_string());
                        if row.clicked() {
                            self.selected = Some(index);
                        }
                        if !ui.is_enabled() {
                            continue;
                        }
                        if row.drag_started_by(egui::PointerButton::Primary) {
                            egui::DragAndDrop::set_payload(ui.ctx(), WavDrag(index));
                        }
                        if let (Some(pointer), Some(_)) =
                            (pointer, row.dnd_hover_payload::<WavDrag>())
                        {
                            let below = pointer.y > row.rect.center().y;
                            let y = if below {
                                row.rect.bottom()
                            } else {
                                row.rect.top()
                            };
                            ui.painter().hline(
                                row.rect.x_range(),
                                y,
                                ui.visuals().selection.stroke,
                            );
                            if let Some(source) = row.dnd_release_payload::<WavDrag>() {
                                drop = Some((source.0, index + usize::from(below)));
                            }
                        }
                    }
                    if ui.is_enabled()
                        && egui::DragAndDrop::has_payload_of_type::<WavDrag>(ui.ctx())
                    {
                        let viewport = ui.clip_rect();
                        if let Some(pointer) = pointer.filter(|pos| viewport.contains(*pos)) {
                            let top = (viewport.top() + 18.0 - pointer.y).max(0.0);
                            let bottom = (pointer.y - (viewport.bottom() - 18.0)).max(0.0);
                            if top != bottom {
                                ui.scroll_with_delta_animation(
                                    egui::vec2(0.0, top - bottom),
                                    egui::style::ScrollAnimation::none(),
                                );
                                ui.ctx().request_repaint();
                            }
                        }
                    }
                });
        });
        if let Some((source, insertion)) = drop {
            if source < self.waves.len() {
                let destination = insertion - usize::from(source < insertion);
                let wave = self.waves.remove(source);
                self.waves.insert(destination, wave);
                self.selected = Some(destination);
                if source != destination {
                    self.reset_result();
                }
            }
        }
    }

    fn confirmation(&mut self, ctx: &Context) {
        let Some((question, _)) = &self.pending else {
            return;
        };
        let dialog = Modal::new(Id::new("confirmation")).show(ctx, |ui| {
            ui.set_max_width(620.0);
            match question {
                Question::Convert { inputs, output } => {
                    ui.heading("PCM仕様の変換を確認");
                    ui.label(
                        "入力の仕様が異なります。変換によりサンプル値が変わる可能性があります。",
                    );
                    ui.strong(format!("出力：{output}"));
                    ScrollArea::vertical().max_height(230.0).show(ui, |ui| {
                        for (path, spec) in inputs {
                            ui.label(path.display().to_string());
                            ui.label(spec);
                            ui.separator();
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("承認して変換・連結").clicked() {
                            return Some(Decision::Approve);
                        }
                        if ui.button("拒否して中止").clicked() {
                            return Some(Decision::Stop);
                        }
                        None
                    })
                    .inner
                }
                Question::Overwrite(path) => {
                    ui.heading("同名ファイルがあります");
                    ui.label(path.display().to_string());
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("上書き").clicked() {
                            return Some(Decision::Approve);
                        }
                        if ui.button("このファイルをスキップ").clicked() {
                            return Some(Decision::Skip);
                        }
                        if ui.button("残りの処理を中止").clicked() {
                            return Some(Decision::Stop);
                        }
                        None
                    })
                    .inner
                }
            }
        });
        if let Some(decision) = dialog
            .inner
            .or_else(|| dialog.should_close().then_some(Decision::Stop))
        {
            if let Some((_, reply)) = self.pending.take() {
                let _ = reply.send(decision);
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(worker) = &self.worker {
            worker.cancel();
        }
        if let Some((_, reply)) = self.pending.take() {
            let _ = reply.send(Decision::Stop);
        }
    }

    fn show_progress(&mut self, ctx: &Context) {
        let Some(worker) = &self.worker else { return };
        let cancelling = worker.cancel.load(Ordering::Relaxed);
        egui::TopBottomPanel::bottom("conversion_progress").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!cancelling, Button::new("中止")).clicked() {
                    self.cancel();
                }
                if cancelling {
                    ui.label("中止処理中…");
                }
                if let Some(progress) = &self.progress {
                    ui.label(format!(
                        "処理済み {}/{}件",
                        progress.completed, progress.total
                    ));
                }
            });
            let fraction = self.progress.as_ref().map_or(0.0, Progress::fraction);
            ui.add(
                egui::ProgressBar::new(fraction)
                    .text(format!("{}%", (fraction * 100.0).floor() as u32)),
            );
            if let Some(progress) = &self.progress {
                if let Some(status) = progress.video_encoder.as_deref() {
                    show_encoder(ui, status);
                }
                ui.label(format!("処理中：{}", progress.current.display()));
            } else {
                ui.label("入力を確認しています…");
            }
        });
    }
}

fn show_error(ui: &mut Ui, error: &Error) {
    ui.label(RichText::new(&error.message).color(ui.visuals().error_fg_color));
    if !error.diagnostic.is_empty() {
        ui.collapsing("診断メッセージ", |ui| {
            ui.label(RichText::new(&error.diagnostic).monospace());
        });
    }
}

fn show_encoder(ui: &mut Ui, status: &EncoderStatus) {
    ui.label(format!("使用エンコーダー：{}", status.actual.label()));
    if let Some(fallback) = &status.fallback {
        ui.label(&fallback.message);
    }
}

fn show_report(ui: &mut Ui, report: &Report, total: usize) {
    let (mut successful, mut skipped, mut failed) = (0, 0, 0);
    for item in &report.items {
        match item.outcome {
            Outcome::Success => successful += 1,
            Outcome::Skipped => skipped += 1,
            Outcome::Failed(_) => failed += 1,
        }
    }
    let status = if report.stopped { "中止" } else { "完了" };
    ui.heading(format!(
        "{status}：処理済み {}/{}件",
        report.items.len(),
        total
    ));
    ui.label(format!(
        "成功 {successful}件 / スキップ {skipped}件 / 失敗 {failed}件"
    ));
    if let Some(status) = report.video_encoder.as_deref() {
        show_encoder(ui, status);
        if let Some(fallback) = &status.fallback {
            ui.collapsing("GPUを使用できなかった理由", |ui| {
                ui.label(RichText::new(&fallback.diagnostic).monospace());
            });
        }
    }
    for (index, item) in report.items.iter().enumerate() {
        ui.push_id(index, |ui| {
            let status = match item.outcome {
                Outcome::Success => "成功",
                Outcome::Skipped => "スキップ",
                Outcome::Failed(_) => "失敗",
            };
            ui.label(format!("{status}：{}", item.output.display()));
            if let Some(input) = &item.input {
                ui.label(format!("入力：{}", input.display()));
            }
            if let Outcome::Failed(error) = &item.outcome {
                show_error(ui, error);
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.receive(ctx);
        let busy = self.worker.is_some();
        if busy && ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.close_after_work = true;
            self.cancel();
        } else if !busy && self.close_after_work {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }

        if !busy {
            let dropped = ctx.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .filter_map(|file| file.path.clone())
                    .collect::<Vec<_>>()
            });
            if !dropped.is_empty() {
                self.add(dropped);
            }
        }

        self.show_progress(ctx);
        egui::CentralPanel::default().show(ctx, |ui| {
            ScrollArea::vertical().id_salt("main").show(ui, |ui| {
                ui.heading("WavFrame");
                if !busy && ctx.input(|input| !input.raw.hovered_files.is_empty()) {
                    ui.strong("ファイルをドロップして追加");
                }
                ui.add_enabled_ui(!busy, |ui| self.inputs(ui));
                ui.separator();
                if !busy && ui.button("変換開始").clicked() {
                    self.start(ctx);
                }
                for notice in &self.notices {
                    ui.label(RichText::new(notice).color(ui.visuals().error_fg_color));
                }
                if let Some(error) = &self.error {
                    show_error(ui, error);
                }
                if let Some(report) = &self.report {
                    let total = self.progress.as_ref().map_or(0, |progress| progress.total);
                    show_report(ui, report, total);
                }
            });
        });
        self.confirmation(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_folder_tracks_replacement_and_removal() {
        let mut app = App::default();
        app.add(vec!["A/one.wav".into(), "B/two.MP3".into()]);
        assert_eq!(app.output_folder, "A");
        app.waves.swap(0, 1);
        app.add(vec!["C/three.wav".into()]);
        assert_eq!(app.output_folder, "A");
        app.report = Some(Report::default());
        app.remove_waves(1..2);
        assert_eq!(app.output_folder, "B");
        assert!(app.report.is_none());
        app.remove_waves(0..2);
        assert!(app.output_folder.is_empty());
        app.add(vec!["D/new.wav".into()]);
        assert_eq!(app.output_folder, "D");
        app.remove_waves(0..1);
        app.add(vec!["E/last.wav".into()]);
        assert_eq!(app.output_folder, "E");
    }

    #[test]
    fn manual_folder_survives_replacement_until_auto_is_selected() {
        let mut app = App {
            manual_folder: true,
            output_folder: "出力先".into(),
            ..App::default()
        };
        app.add(vec!["A/one.wav".into()]);
        app.remove_waves(0..1);
        app.add(vec!["B/two.wav".into(), "C/three.wav".into()]);
        assert_eq!(app.output_folder, "出力先");
        app.use_wave_folder();
        assert_eq!(app.output_folder, "B");
        app.remove_waves(0..1);
        assert_eq!(app.output_folder, "C");
    }

    #[test]
    fn dragging_wave_rows_inserts_them_in_display_order() {
        let ctx = Context::default();
        let mut app = App {
            waves: ["first.wav", "second.wav", "third.wav"]
                .map(PathBuf::from)
                .to_vec(),
            ..App::default()
        };
        let mut frame = |events| {
            ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| app.wave_list(ui));
                },
            )
        };
        let layout = frame(Vec::new());
        let row_label = |label| {
            layout
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.visual_bounding_rect().center())
                    }
                    _ => None,
                })
                .expect("WAV row label")
        };
        let first = row_label("1. first.wav");
        let last = row_label("3. third.wav") + egui::vec2(0.0, 4.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(first), button(first, true)]);
        frame(vec![egui::Event::PointerMoved(last)]);
        frame(vec![button(last, false)]);
        assert_eq!(
            app.waves,
            ["second.wav", "third.wav", "first.wav"].map(PathBuf::from)
        );
        assert_eq!(app.selected, Some(2));
    }
}
