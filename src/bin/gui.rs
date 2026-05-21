#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use eframe::egui;
use saturn_patcher::{Progress, Ssp, apply_ssp, load_ssp};

#[derive(PartialEq, Clone, Copy)]
enum Theme {
    System,
    Light,
    Dark,
}

#[derive(Default, Clone, PartialEq)]
enum FileStatus {
    #[default]
    Pending,
    SourceOk,
    Patched,
    Failed,
}

enum WorkerEvent {
    Progress(Progress),
    Finished(Result<(), String>),
}

struct App {
    ssp_path: Option<PathBuf>,
    ssp: Option<Ssp>,
    bin_path: Option<PathBuf>,
    file_status: HashMap<String, FileStatus>,
    log: Vec<String>,
    patching: bool,
    rx: Option<Receiver<WorkerEvent>>,
    error: Option<String>,
    theme: Theme,
    last_applied_theme: Option<Theme>,
}

impl App {
    fn new() -> Self {
        Self {
            ssp_path: None,
            ssp: None,
            bin_path: None,
            file_status: HashMap::new(),
            log: Vec::new(),
            patching: false,
            rx: None,
            error: None,
            theme: Theme::System,
            last_applied_theme: None,
        }
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        if self.last_applied_theme == Some(self.theme) {
            return;
        }
        let dark = match self.theme {
            Theme::Light => false,
            Theme::Dark => true,
            Theme::System => match dark_light::detect() {
                Ok(dark_light::Mode::Light) => false,
                _ => true,
            },
        };
        ctx.set_visuals(if dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });
        self.last_applied_theme = Some(self.theme);
    }

    fn load_ssp_from(&mut self, path: PathBuf) {
        match load_ssp(&path) {
            Ok(ssp) => {
                self.file_status.clear();
                for p in &ssp.patches {
                    self.file_status
                        .insert(p.filename.clone(), FileStatus::Pending);
                }
                self.log.push(format!(
                    "Loaded {} ({} files)",
                    path.display(),
                    ssp.patches.len()
                ));
                self.ssp_path = Some(path);
                self.ssp = Some(ssp);
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("Failed to load .ssp: {}", e));
            }
        }
    }

    fn set_bin(&mut self, path: PathBuf) {
        self.log.push(format!("BIN: {}", path.display()));
        self.bin_path = Some(path);
    }

    fn handle_drop(&mut self, path: PathBuf) {
        let lower = path.to_string_lossy().to_lowercase();
        if lower.ends_with(".ssp") {
            self.load_ssp_from(path);
        } else if lower.ends_with(".bin") || lower.ends_with(".iso") || lower.ends_with(".img") {
            self.set_bin(path);
        } else if lower.ends_with(".cue") {
            self.error = Some(format!(
                "Drop the Track 1 .bin (not the .cue): {}",
                path.display()
            ));
        } else {
            self.error = Some(format!("Unsupported file: {}", path.display()));
        }
    }

    fn start_patching(&mut self, ctx: egui::Context) {
        let ssp = self.ssp.clone().unwrap();
        let bin = self.bin_path.clone().unwrap();
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.patching = true;
        self.error = None;
        for v in self.file_status.values_mut() {
            *v = FileStatus::Pending;
        }
        self.log.push(format!("Applying patch to {}", bin.display()));

        thread::spawn(move || {
            let tx_inner = tx.clone();
            let ctx_inner = ctx.clone();
            let result = apply_ssp(&ssp, &bin, move |ev| {
                let _ = tx_inner.send(WorkerEvent::Progress(ev));
                ctx_inner.request_repaint();
            })
            .map_err(|e| e.to_string());
            let _ = tx.send(WorkerEvent::Finished(result));
            ctx.request_repaint();
        });
    }

    fn drain_events(&mut self) {
        let Some(rx) = self.rx.as_ref() else { return };
        loop {
            let ev = match rx.try_recv() {
                Ok(e) => e,
                Err(_) => break,
            };
            match ev {
                WorkerEvent::Progress(p) => match p {
                    Progress::Start {
                        filename,
                        lba,
                        size,
                    } => {
                        self.log
                            .push(format!("  {} (LBA {}, {} bytes)", filename, lba, size));
                    }
                    Progress::SourceVerified { filename } => {
                        self.file_status.insert(filename, FileStatus::SourceOk);
                    }
                    Progress::Patched {
                        filename,
                        bytes_written,
                    } => {
                        self.file_status
                            .insert(filename.clone(), FileStatus::Patched);
                        self.log
                            .push(format!("  {} → wrote {} bytes", filename, bytes_written));
                    }
                    Progress::Done => {}
                },
                WorkerEvent::Finished(r) => {
                    self.patching = false;
                    match r {
                        Ok(()) => self.log.push("Done.".to_string()),
                        Err(e) => {
                            self.error = Some(e.clone());
                            self.log.push(format!("ERROR: {}", e));
                            for v in self.file_status.values_mut() {
                                if *v != FileStatus::Patched {
                                    *v = FileStatus::Failed;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.apply_theme(ctx);

        // Drag and drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        for p in dropped {
            self.handle_drop(p);
        }

        self.drain_events();

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Saturn Patcher");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("theme")
                        .selected_text(match self.theme {
                            Theme::System => "Theme: System",
                            Theme::Light => "Theme: Light",
                            Theme::Dark => "Theme: Dark",
                        })
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(&mut self.theme, Theme::System, "System")
                                .clicked()
                                | ui.selectable_value(&mut self.theme, Theme::Light, "Light")
                                    .clicked()
                                | ui.selectable_value(&mut self.theme, Theme::Dark, "Dark")
                                    .clicked()
                            {
                                self.last_applied_theme = None;
                            }
                        });
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.label("Drop the .ssp and the Track 1 .bin onto this window, or use the buttons below.");
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                if ui.button("Open .ssp…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("Sega Saturn Patcher", &["ssp"])
                        .pick_file()
                    {
                        self.load_ssp_from(p);
                    }
                }
                ui.label(path_label(&self.ssp_path));
            });

            ui.horizontal(|ui| {
                if ui.button("Open Track 1 .bin…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("BIN / ISO", &["bin", "iso", "img"])
                        .pick_file()
                    {
                        self.set_bin(p);
                    }
                }
                ui.label(path_label(&self.bin_path));
            });

            ui.separator();

            if let Some(ssp) = &self.ssp {
                if let Some(v) = &ssp.version {
                    ui.label(format!("SSP version: {}", v));
                }
                ui.label(format!("{} file(s) to patch:", ssp.patches.len()));
                egui::ScrollArea::vertical()
                    .id_salt("files")
                    .max_height(200.0)
                    .show(ui, |ui| {
                        for p in &ssp.patches {
                            let status = self
                                .file_status
                                .get(&p.filename)
                                .cloned()
                                .unwrap_or_default();
                            let (icon, color) = match status {
                                FileStatus::Pending => ("○", egui::Color32::GRAY),
                                FileStatus::SourceOk => ("…", egui::Color32::YELLOW),
                                FileStatus::Patched => ("✔", egui::Color32::from_rgb(80, 200, 120)),
                                FileStatus::Failed => ("✘", egui::Color32::from_rgb(220, 80, 80)),
                            };
                            ui.horizontal(|ui| {
                                ui.colored_label(color, icon);
                                ui.monospace(&p.filename);
                                ui.weak(format!(
                                    "(src md5 {})",
                                    &p.expected_source_md5[..8.min(p.expected_source_md5.len())]
                                ));
                            });
                        }
                    });
            }

            ui.separator();

            let can_apply = self.ssp.is_some() && self.bin_path.is_some() && !self.patching;
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        can_apply,
                        egui::Button::new("Apply Patch").min_size(egui::vec2(140.0, 28.0)),
                    )
                    .clicked()
                {
                    self.start_patching(ctx.clone());
                }
                if self.patching {
                    ui.spinner();
                    ui.label("Patching…");
                }
            });

            if let Some(err) = &self.error {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(220, 80, 80), err);
            }

            ui.separator();
            ui.label("Log:");
            egui::ScrollArea::vertical()
                .id_salt("log")
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.log {
                        ui.label(line);
                    }
                });
        });

        if self.patching {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

fn path_label(p: &Option<PathBuf>) -> String {
    match p {
        Some(p) => p
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| p.display().to_string()),
        None => "(none)".into(),
    }
}

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([760.0, 640.0])
            .with_min_inner_size([520.0, 400.0])
            .with_title("Saturn Patcher"),
        ..Default::default()
    };
    eframe::run_native(
        "Saturn Patcher",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
