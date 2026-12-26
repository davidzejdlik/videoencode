use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, ScrollArea, Stroke,
    TextEdit, Ui, Vec2,
};
use videoencode_core::models::{ModelsListReport, WeightStatus};
use videoencode_core::updater::UpdateInfo;
use videoencode_core::{
    capacity, keygen, preset_config, CancelToken, CapacityResult, CoreError, DecodeRequest,
    DecodeResult, EncodeRequest, EncodeResult, InspectResult, ProgressEvent, ToolsReport,
};

use crate::models::{
    default_raw_output_path, default_stego_output_path, file_name_str, is_valid_url,
    resolve_decode_output_path, reveal_in_file_manager, user_downloads_dir, AppMode, Formatters,
    LogEntry, LogLevel, PresetOption, StegoPayloadSource,
};
use crate::theme::{
    self, card_frame, glass_badge, glass_card_frame, kv_row, metric_tile, paint_accent_strip,
    pill_badge, sidebar_frame, tinted_banner_frame, with_alpha, Palette, SeasonalTheme,
    ThemeSelection,
};
use crate::worker::{
    spawn_check_updates, spawn_decode, spawn_encode, spawn_inspect, spawn_install_update,
    spawn_model_download, spawn_model_list, spawn_model_remove, spawn_model_verify,
    spawn_probe_tools, WorkerChannel, WorkerMessage,
};

const MAX_LOG_ENTRIES: usize = 500;

pub struct VideoEncodeApp {
    pub theme_selection: ThemeSelection,
    pub app_started: Instant,
    pub last_applied_theme: Option<SeasonalTheme>,

    pub mode: AppMode,
    pub selected_file: Option<PathBuf>,
    pub selected_file_size: Option<u64>,
    pub cover_video_path: Option<PathBuf>,
    pub cover_video_size: Option<u64>,
    pub payload_source: StegoPayloadSource,
    pub secret_text: String,
    pub password_text: String,
    pub keyfile_path: Option<PathBuf>,
    pub stego_repeats: usize,
    pub show_preset_explanation: bool,
    pub show_how_it_works: bool,
    pub show_model_manager: bool,
    pub models_report: Option<ModelsListReport>,
    pub model_busy: bool,
    pub model_cancel: Option<CancelToken>,
    pub model_status_msg: Option<String>,
    pub model_progress_pct: f32,

    pub youtube_url_text: String,
    pub output_path: Option<PathBuf>,
    pub preset: PresetOption,
    pub overwrite_existing: bool,

    pub is_working: bool,
    pub active_cancel: Option<CancelToken>,
    pub status_message: String,
    pub error_message: Option<String>,

    pub progress_event: Option<ProgressEvent>,
    pub operation_started: Option<Instant>,
    pub elapsed_seconds: f64,
    pub last_logged_phase: Option<String>,
    pub last_logged_frame_time: Option<Instant>,

    pub logs: Vec<LogEntry>,
    pub show_log: bool,
    pub scroll_log_to_bottom: bool,

    pub capacity_cache: HashMap<PresetOption, CapacityResult>,
    pub encode_result: Option<EncodeResult>,
    pub decode_result: Option<DecodeResult>,
    pub inspect_result: Option<InspectResult>,
    pub copied_sha_until: Option<Instant>,
    pub copied_log_until: Option<Instant>,

    pub tools_report: ToolsReport,
    pub probing_tools: bool,
    pub worker: WorkerChannel,

    pub update_info: Option<UpdateInfo>,
    pub checking_updates: bool,
    pub updating: bool,
    pub update_cancel: Option<CancelToken>,
    pub update_status_msg: Option<String>,
    pub update_status_is_error: bool,
    pub update_progress_pct: f32,
    pub update_dismissed: bool,
    pub update_auto_checked: bool,
    pub update_manual_check: bool,
    pub pending_close: bool,

    pub smoke_test: bool,
    pub smoke_frames_rendered: u32,
}

impl VideoEncodeApp {
    pub fn new(cc: &eframe::CreationContext<'_>, tools: ToolsReport, smoke_test: bool) -> Self {
        let mut app = Self::with_tools(tools, smoke_test);
        let active = app.theme_selection.resolved();
        theme::apply_theme(&cc.egui_ctx, active);
        app.last_applied_theme = Some(active);
        app
    }

    pub fn with_tools(tools: ToolsReport, smoke_test: bool) -> Self {
        let mut app = Self {
            theme_selection: theme::load_saved_theme_selection(),
            app_started: Instant::now(),
            last_applied_theme: None,
            mode: AppMode::Encode,
            selected_file: None,
            selected_file_size: None,
            cover_video_path: None,
            cover_video_size: None,
            payload_source: StegoPayloadSource::File,
            secret_text: String::new(),
            password_text: String::new(),
            keyfile_path: None,
            stego_repeats: 2,
            show_preset_explanation: true,
            show_how_it_works: false,
            show_model_manager: false,
            models_report: None,
            model_busy: false,
            model_cancel: None,
            model_status_msg: None,
            model_progress_pct: 0.0,
            youtube_url_text: String::new(),
            output_path: None,
            preset: PresetOption::Max,
            overwrite_existing: false,
            is_working: false,
            active_cancel: None,
            status_message: "Ready".to_string(),
            error_message: None,
            progress_event: None,
            operation_started: None,
            elapsed_seconds: 0.0,
            last_logged_phase: None,
            last_logged_frame_time: None,
            logs: Vec::new(),
            show_log: true,
            scroll_log_to_bottom: false,
            capacity_cache: HashMap::new(),
            encode_result: None,
            decode_result: None,
            inspect_result: None,
            copied_sha_until: None,
            copied_log_until: None,
            tools_report: tools,
            probing_tools: false,
            worker: WorkerChannel::default(),
            update_info: None,
            checking_updates: false,
            updating: false,
            update_cancel: None,
            update_status_msg: None,
            update_status_is_error: false,
            update_progress_pct: 0.0,
            update_dismissed: false,
            update_auto_checked: false,
            update_manual_check: false,
            pending_close: false,
            smoke_test,
            smoke_frames_rendered: 0,
        };

        app.refresh_capacity_for_preset(app.preset);
        app.log_tool_diagnostics();
        app
    }

    fn log_tool_diagnostics(&mut self) {
        if let Some(summary) = self.tools_report.missing_required_summary() {
            self.append_log(summary, LogLevel::Error);
        } else {
            let ff_ver = self
                .tools_report
                .ffmpeg
                .version
                .as_deref()
                .unwrap_or("available");
            self.append_log(format!("Tools ready: {ff_ver}"), LogLevel::Info);
        }
        if !self.tools_report.yt_dlp.available {
            self.append_log(
                format!(
                    "Optional yt-dlp not found on PATH ({})",
                    self.tools_report.yt_dlp.install_hint
                ),
                LogLevel::Info,
            );
        }
    }

    fn refresh_capacity_for_preset(&mut self, preset: PresetOption) -> Option<&CapacityResult> {
        if let std::collections::hash_map::Entry::Vacant(e) = self.capacity_cache.entry(preset) {
            if let Ok(cfg) = preset_config(preset.id()) {
                let cap = capacity(preset.id(), &cfg, 1.0);
                e.insert(cap);
            }
        }
        self.capacity_cache.get(&preset)
    }

    pub fn append_log(&mut self, message: impl Into<String>, level: LogLevel) {
        self.logs.push(LogEntry::new(level, message));
        if self.logs.len() > MAX_LOG_ENTRIES {
            let excess = self.logs.len() - MAX_LOG_ENTRIES;
            self.logs.drain(0..excess);
        }
        self.scroll_log_to_bottom = true;
    }

    fn has_secret(&self) -> bool {
        !self.password_text.is_empty() || self.keyfile_path.is_some()
    }

    fn trimmed_url(&self) -> &str {
        self.youtube_url_text.trim()
    }

    fn has_valid_url(&self) -> bool {
        is_valid_url(self.trimmed_url())
    }

    fn has_decode_or_inspect_source(&self) -> bool {
        self.selected_file.is_some() || self.has_valid_url()
    }

    fn can_start_encode(&self) -> bool {
        if self.preset.is_stego() {
            if self.cover_video_path.is_none() {
                return false;
            }
            if self.payload_source == StegoPayloadSource::SecretText {
                !self.secret_text.is_empty()
            } else {
                self.selected_file.is_some()
            }
        } else {
            self.selected_file.is_some()
        }
    }

    fn default_output_placeholder(&self) -> String {
        if self.preset.is_stego() {
            if let Some(cover) = &self.cover_video_path {
                return file_name_str(&default_stego_output_path(cover));
            }
            return "Next to cover video (<cover>_stego.mp4)".to_string();
        }
        match &self.selected_file {
            Some(file) => format!("{}{}", file_name_str(file), self.preset.file_extension()),
            None => "Default next to input".to_string(),
        }
    }

    fn encode_button_title(&self) -> &'static str {
        if self.preset.is_stego_sei() {
            if self.has_secret() {
                "Encrypt & Hide in Bitstream (Zero Re-encode)"
            } else {
                "Hide in Bitstream (Unencrypted)"
            }
        } else if self.preset.is_stego() {
            if self.has_secret() {
                "Encrypt & Embed into Cover Video (QIM)"
            } else {
                "Embed into Cover Video (Unencrypted)"
            }
        } else {
            "Encode to Video + Audio"
        }
    }

    fn drop_prompt(&self) -> &'static str {
        match self.mode {
            AppMode::Encode => {
                if self.preset.is_stego() {
                    "Drop the secret file (photo, doc, zip…) to hide"
                } else {
                    "Drop any file here to encode into video + audio"
                }
            }
            AppMode::Decode => "Drop an encoded or stego .mp4, .mkv, or .nut file to decode",
            AppMode::Inspect => "Drop an encoded or stego .mp4, .mkv, or .nut file to inspect",
        }
    }

    fn set_selected_file(&mut self, path: PathBuf, ctx: Option<&egui::Context>) {
        let size = std::fs::metadata(&path).ok().map(|m| m.len());
        let name = file_name_str(&path);
        self.selected_file = Some(path.clone());
        self.youtube_url_text.clear();
        self.selected_file_size = size;
        self.error_message = None;
        self.encode_result = None;
        self.decode_result = None;
        self.inspect_result = None;
        self.progress_event = None;
        self.status_message = format!("Selected {name}");

        let size_note = size
            .map(|s| format!(" ({})", Formatters::bytes(s)))
            .unwrap_or_default();
        self.append_log(format!("Selected {name}{size_note}"), LogLevel::Info);

        if self.mode == AppMode::Encode && !self.preset.is_stego() {
            self.output_path = Some(default_raw_output_path(&path, self.preset));
        } else if self.mode != AppMode::Encode {
            self.output_path = None;
        }

        if self.mode == AppMode::Inspect {
            if let Some(egui_ctx) = ctx {
                self.start_inspect(egui_ctx, path.to_string_lossy().into_owned(), name);
            }
        }
    }

    fn clear_selection(&mut self) {
        self.selected_file = None;
        self.selected_file_size = None;
        if self.mode != AppMode::Encode || !self.preset.is_stego() {
            self.output_path = None;
        }
        self.error_message = None;
        self.encode_result = None;
        self.decode_result = None;
        self.inspect_result = None;
        self.progress_event = None;
        self.status_message = "Ready".to_string();
    }

    fn on_preset_changed(&mut self, old_preset: PresetOption) {
        self.refresh_capacity_for_preset(self.preset);
        if self.mode != AppMode::Encode {
            return;
        }
        if self.preset.is_stego() {
            if let Some(cover) = &self.cover_video_path {
                self.output_path = Some(default_stego_output_path(cover));
            } else if !old_preset.is_stego() {
                self.output_path = None;
            }
        } else if let Some(file) = &self.selected_file {
            if let Some(current_out) = &self.output_path {
                if current_out.parent() == file.parent()
                    && file_name_str(current_out).starts_with(&file_name_str(file))
                {
                    self.output_path = Some(default_raw_output_path(file, self.preset));
                }
            } else {
                self.output_path = Some(default_raw_output_path(file, self.preset));
            }
        } else if old_preset.is_stego() {
            self.output_path = None;
        }
    }

    fn on_mode_changed(&mut self, ctx: &egui::Context) {
        self.error_message = None;
        self.encode_result = None;
        self.decode_result = None;
        if !self.is_working {
            self.status_message = "Ready".to_string();
        }
        if self.mode == AppMode::Inspect {
            if let Some(file) = self.selected_file.clone() {
                let label = file_name_str(&file);
                self.start_inspect(ctx, file.to_string_lossy().into_owned(), label);
            } else if self.has_valid_url() {
                let url = self.trimmed_url().to_string();
                self.start_inspect(ctx, url.clone(), url);
            }
        }
    }

    fn choose_input_file(&mut self, ctx: &egui::Context) {
        if let Some(path) = rfd::FileDialog::new().set_title("Choose File").pick_file() {
            self.set_selected_file(path, Some(ctx));
        }
    }

    fn choose_cover_video(&mut self) {
        let mut dlg = rfd::FileDialog::new().set_title("Choose Cover Video");
        dlg = dlg.add_filter(
            "Video Files",
            &["mp4", "mov", "mkv", "avi", "ts", "m4v", "webm"],
        );
        if let Some(path) = dlg.pick_file() {
            let size = std::fs::metadata(&path).ok().map(|m| m.len());
            let name = file_name_str(&path);
            self.cover_video_size = size;
            self.output_path = Some(default_stego_output_path(&path));
            self.cover_video_path = Some(path);
            self.append_log(format!("Cover video set to {name}"), LogLevel::Info);
        }
    }

    fn choose_keyfile(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .set_title("Select Keyfile")
            .pick_file()
        {
            let name = file_name_str(&path);
            self.keyfile_path = Some(path);
            self.password_text.clear();
            self.append_log(format!("Keyfile selected: {name}"), LogLevel::Info);
        }
    }

    fn choose_encode_output(&mut self) {
        let mut dlg = rfd::FileDialog::new().set_title("Save Encoded Output");
        if self.preset.is_stego() {
            if let Some(cover) = &self.cover_video_path {
                if let Some(parent) = cover.parent().filter(|p| !p.as_os_str().is_empty()) {
                    dlg = dlg.set_directory(parent);
                }
                dlg = dlg.set_file_name(file_name_str(&default_stego_output_path(cover)));
            }
        } else if let Some(file) = &self.selected_file {
            if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
                dlg = dlg.set_directory(parent);
            }
            dlg = dlg.set_file_name(format!(
                "{}{}",
                file_name_str(file),
                self.preset.file_extension()
            ));
        }
        if let Some(path) = dlg.save_file() {
            let name = file_name_str(&path);
            self.output_path = Some(path);
            self.append_log(format!("Output path set to {name}"), LogLevel::Info);
        }
    }

    fn choose_decode_output_folder(&mut self) {
        let mut dlg = rfd::FileDialog::new().set_title("Select Output Folder");
        if let Some(dir) = self
            .output_path
            .as_deref()
            .filter(|p| p.is_dir())
            .or_else(|| {
                self.selected_file
                    .as_deref()
                    .and_then(|p| p.parent())
                    .filter(|p| !p.as_os_str().is_empty())
            })
        {
            dlg = dlg.set_directory(dir);
        }
        if let Some(path) = dlg.pick_folder() {
            self.append_log(
                format!("Output folder set to {}", path.display()),
                LogLevel::Info,
            );
            self.output_path = Some(path);
        }
    }

    fn run_keygen(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .set_title("Save Generated Keyfile")
            .set_file_name("stego_secret.key")
            .save_file()
        else {
            return;
        };

        match keygen(&path, true) {
            Ok(res) => {
                let kf = PathBuf::from(&res.keyfile_path);
                let name = file_name_str(&kf);
                self.keyfile_path = Some(kf);
                self.password_text.clear();
                self.error_message = None;
                self.append_log(
                    format!("Generated 256-bit keyfile: {name}"),
                    LogLevel::Success,
                );
                self.status_message = format!("Keyfile saved to {name}");
            }
            Err(err) => {
                let msg = err.to_string();
                self.error_message = Some(msg.clone());
                self.append_log(format!("Keygen failed: {msg}"), LogLevel::Error);
            }
        }
    }

    fn begin_operation(&mut self, status: impl Into<String>) -> CancelToken {
        let cancel = CancelToken::new();
        self.is_working = true;
        self.active_cancel = Some(cancel.clone());
        self.progress_event = None;
        self.last_logged_phase = None;
        self.last_logged_frame_time = None;
        self.error_message = None;
        self.operation_started = Some(Instant::now());
        self.elapsed_seconds = 0.0;
        self.status_message = status.into();
        cancel
    }

    fn start_encode(&mut self, ctx: &egui::Context) {
        if self.is_working || !self.can_start_encode() {
            return;
        }
        let cfg = match preset_config(self.preset.id()) {
            Ok(c) => c,
            Err(e) => {
                let msg = e.to_string();
                self.error_message = Some(msg.clone());
                self.append_log(format!("Error: {msg}"), LogLevel::Error);
                return;
            }
        };

        let is_text =
            self.preset.is_stego() && self.payload_source == StegoPayloadSource::SecretText;
        let input_path = if is_text {
            None
        } else {
            self.selected_file.clone()
        };
        let text_data = if is_text {
            Some(self.secret_text.clone())
        } else {
            None
        };
        let cover_path = if self.preset.is_stego() {
            self.cover_video_path.clone()
        } else {
            None
        };
        let password = if self.preset.is_stego()
            && self.keyfile_path.is_none()
            && !self.password_text.is_empty()
        {
            Some(self.password_text.clone())
        } else {
            None
        };
        let keyfile = if self.preset.is_stego() {
            self.keyfile_path.clone()
        } else {
            None
        };

        let label = if is_text {
            "secret text".to_string()
        } else {
            input_path
                .as_deref()
                .map(file_name_str)
                .unwrap_or_else(|| "payload".to_string())
        };

        self.encode_result = None;
        let status = if self.preset.is_stego() {
            format!("Hiding {label}…")
        } else {
            format!("Encoding {label}…")
        };
        let cancel = self.begin_operation(status);
        self.append_log(
            format!("Starting encode: {label} [preset={}]", self.preset.id()),
            LogLevel::Info,
        );

        let req = EncodeRequest {
            preset: self.preset.id().to_string(),
            config: cfg,
            input_path,
            output_path: self.output_path.clone(),
            cover_path,
            text_data,
            password,
            keyfile,
            repeats: self.stego_repeats.clamp(1, 5),
            crf: None,
        };
        spawn_encode(self.worker.tx.clone(), ctx.clone(), req, cancel);
    }

    fn start_decode(&mut self, ctx: &egui::Context) {
        if self.is_working || !self.has_decode_or_inspect_source() {
            return;
        }
        let downloads = user_downloads_dir();
        let (source, label, resolved_output) = if let Some(video) = &self.selected_file {
            let out = resolve_decode_output_path(
                self.output_path.as_deref(),
                Some(video.as_path()),
                false,
                downloads.as_deref(),
            );
            (
                video.to_string_lossy().into_owned(),
                file_name_str(video),
                out,
            )
        } else if self.has_valid_url() {
            let url = self.trimmed_url().to_string();
            let out = resolve_decode_output_path(
                self.output_path.as_deref(),
                None,
                true,
                downloads.as_deref(),
            );
            (url.clone(), url, out)
        } else {
            return;
        };

        self.decode_result = None;
        let cancel = self.begin_operation(format!("Decoding {label}…"));
        self.append_log(format!("Starting decode: {label}"), LogLevel::Info);

        let password = if self.keyfile_path.is_none() && !self.password_text.is_empty() {
            Some(self.password_text.clone())
        } else {
            None
        };
        let req = DecodeRequest {
            source,
            output_path: resolved_output,
            force: self.overwrite_existing,
            password,
            keyfile: self.keyfile_path.clone(),
        };
        spawn_decode(self.worker.tx.clone(), ctx.clone(), req, cancel);
    }

    fn start_inspect(&mut self, ctx: &egui::Context, source: String, label: String) {
        if self.is_working {
            return;
        }
        self.inspect_result = None;
        let cancel = self.begin_operation("Inspecting metadata…");
        self.append_log(format!("Inspecting {label}…"), LogLevel::Info);

        let password = if self.keyfile_path.is_none() && !self.password_text.is_empty() {
            Some(self.password_text.clone())
        } else {
            None
        };
        spawn_inspect(
            self.worker.tx.clone(),
            ctx.clone(),
            source,
            password,
            self.keyfile_path.clone(),
            cancel,
        );
    }

    pub fn handle_worker_message(&mut self, msg: WorkerMessage) {
        match msg {
            WorkerMessage::Progress(ev) => {
                if self.updating && ev.phase == "updating" {
                    if let Some(p) = ev.percent {
                        self.update_progress_pct = (p as f32 / 100.0).clamp(0.0, 1.0);
                    }
                    self.update_status_is_error = false;
                    self.update_status_msg = Some(if let Some(p) = ev.percent {
                        format!("{} ({p:.0}%)", ev.message)
                    } else {
                        ev.message
                    });
                    return;
                }
                if self.model_busy && ev.phase == "downloading" {
                    if let Some(p) = ev.percent {
                        self.model_progress_pct = (p as f32 / 100.0).clamp(0.0, 1.0);
                    }
                    self.model_status_msg = Some(format!(
                        "{} ({:.1}%)",
                        ev.message,
                        ev.percent.unwrap_or(0.0)
                    ));
                    return;
                }
                self.status_message = ev.message.clone();
                let now = Instant::now();
                let phase_changed = self.last_logged_phase.as_deref() != Some(ev.phase.as_str());
                let should_throttle_log = self
                    .last_logged_frame_time
                    .map(|t| now.duration_since(t) >= Duration::from_secs(1))
                    .unwrap_or(true);

                if phase_changed {
                    self.last_logged_phase = Some(ev.phase.clone());
                    self.last_logged_frame_time = Some(now);
                    let mut line = ev.message.clone();
                    if let Some(pct) = ev.percent {
                        line.push_str(&format!(" ({pct:.0}%)"));
                    }
                    self.append_log(line, LogLevel::Progress);
                } else if should_throttle_log {
                    self.last_logged_frame_time = Some(now);
                    let mut line = ev.message.clone();
                    if let Some(rate) = ev.throughput_bytes_per_sec {
                        if rate > 0.0 {
                            line.push_str(&format!(" • {}", Formatters::rate_bytes_per_sec(rate)));
                        }
                    }
                    self.append_log(line, LogLevel::Progress);
                }
                self.progress_event = Some(ev);
            }
            WorkerMessage::EncodeDone(res) => {
                self.finish_operation();
                match res {
                    Ok(enc) => {
                        let out_name = file_name_str(Path::new(&enc.output_path));
                        self.status_message = format!(
                            "Encoded {out_name} in {}",
                            Formatters::seconds(enc.elapsed_sec)
                        );
                        self.append_log(
                            format!(
                                "Done: {}, {} frame(s) in {}",
                                Formatters::bytes(enc.output_size),
                                enc.frames,
                                Formatters::seconds(enc.elapsed_sec)
                            ),
                            LogLevel::Success,
                        );
                        self.encode_result = Some(enc);
                    }
                    Err(err) => self.handle_operation_error(err),
                }
            }
            WorkerMessage::DecodeDone(res) => {
                self.finish_operation();
                match res {
                    Ok(dec) => {
                        let out_name = file_name_str(Path::new(&dec.output_path));
                        self.status_message = format!("Decoded & verified {out_name}");
                        let mut done_msg = format!(
                            "Done (SHA-256 verified): {} in {}",
                            Formatters::bytes(dec.file_size),
                            Formatters::seconds(dec.elapsed_sec)
                        );
                        if let Some(fixed) = dec.rs_corrected_bytes {
                            if fixed > 0 {
                                done_msg.push_str(&format!(" • FEC fixed {fixed} B"));
                            }
                        }
                        self.append_log(done_msg, LogLevel::Success);
                        self.decode_result = Some(dec);
                    }
                    Err(err) => self.handle_operation_error(err),
                }
            }
            WorkerMessage::InspectDone(res) => {
                self.finish_operation();
                match res {
                    Ok(insp) => {
                        self.status_message = format!("Inspected {}", insp.header.filename);
                        self.append_log(
                            format!(
                                "Found {} ({})",
                                insp.header.filename,
                                Formatters::bytes(insp.header.file_size)
                            ),
                            LogLevel::Success,
                        );
                        self.inspect_result = Some(insp);
                    }
                    Err(err) => self.handle_operation_error(err),
                }
            }
            WorkerMessage::ToolsProbed(report) => {
                self.probing_tools = false;
                self.tools_report = report;
                self.log_tool_diagnostics();
            }
            WorkerMessage::ModelsListed(report) => {
                self.models_report = Some(report);
            }
            WorkerMessage::ModelDownloadDone(res) => {
                self.model_busy = false;
                self.model_cancel = None;
                match res {
                    Ok(done) => {
                        self.model_progress_pct = 1.0;
                        self.model_status_msg = Some(format!("Verified {}", done.id));
                        self.append_log(
                            format!("Model ready: {} ({} B)", done.id, done.size_bytes),
                            LogLevel::Success,
                        );
                    }
                    Err(err) => {
                        self.model_status_msg = Some(err.to_string());
                        self.append_log(format!("Model download error: {err}"), LogLevel::Error);
                    }
                }
                // Trigger refresh on next paint if needed via flag
            }
            WorkerMessage::ModelRemoveDone(res) => {
                self.model_busy = false;
                match res {
                    Ok(rm) => {
                        self.model_status_msg = Some(format!("Removed {}", rm.id));
                        self.append_log(format!("Removed model cache: {}", rm.id), LogLevel::Info);
                    }
                    Err(err) => {
                        self.model_status_msg = Some(err.to_string());
                        self.append_log(format!("Model remove error: {err}"), LogLevel::Error);
                    }
                }
            }
            WorkerMessage::ModelVerifyDone(res) => {
                self.model_busy = false;
                match res {
                    Ok(rep) => {
                        self.model_status_msg = Some(if rep.ok {
                            "All cached models verified".to_string()
                        } else {
                            "One or more models missing or corrupt".to_string()
                        });
                    }
                    Err(err) => {
                        self.model_status_msg = Some(err.to_string());
                    }
                }
            }
            WorkerMessage::UpdateCheckDone(res) => {
                self.checking_updates = false;
                let was_manual = self.update_manual_check;
                self.update_manual_check = false;
                match res {
                    Ok(info) => {
                        if info.update_available {
                            self.update_dismissed = false;
                            self.update_status_is_error = false;
                            self.update_status_msg = None;
                            self.append_log(
                                format!(
                                    "Update available: {} (current v{})",
                                    info.latest_version, info.current_version
                                ),
                                LogLevel::Info,
                            );
                        } else if was_manual {
                            self.update_status_is_error = false;
                            self.update_status_msg =
                                Some(format!("You're up to date (v{}).", info.current_version));
                            self.append_log(
                                format!("App is up to date (v{}).", info.current_version),
                                LogLevel::Info,
                            );
                        }
                        self.update_info = Some(info);
                    }
                    Err(err) => {
                        if was_manual {
                            self.update_status_is_error = true;
                            self.update_status_msg = Some(err.to_string());
                            self.append_log(format!("Update check failed: {err}"), LogLevel::Error);
                        }
                    }
                }
            }
            WorkerMessage::UpdateInstallDone(res) => {
                self.updating = false;
                self.update_cancel = None;
                match res {
                    Ok(done) => {
                        self.update_progress_pct = 1.0;
                        self.update_status_is_error = false;
                        self.update_status_msg = Some(done.message.clone());
                        self.append_log(done.message, LogLevel::Success);
                        if done.relaunch_initiated {
                            self.pending_close = true;
                        }
                    }
                    Err(err) => {
                        self.update_status_is_error = true;
                        let msg = err.to_string();
                        self.update_status_msg = Some(msg.clone());
                        self.append_log(format!("Update failed: {msg}"), LogLevel::Error);
                    }
                }
            }
        }
    }

    fn finish_operation(&mut self) {
        if let Some(started) = self.operation_started.take() {
            self.elapsed_seconds = started.elapsed().as_secs_f64();
        }
        self.is_working = false;
        self.active_cancel = None;
    }

    fn handle_operation_error(&mut self, err: CoreError) {
        let msg = err.to_string();
        if err.is_cancelled() {
            self.status_message = "Cancelled".to_string();
            self.error_message = Some("Operation cancelled by user.".to_string());
            self.append_log("Operation cancelled.", LogLevel::Error);
        } else if matches!(err, CoreError::MissingTool { .. }) {
            self.status_message = "Missing external tool".to_string();
            self.error_message = Some(msg.clone());
            self.append_log(format!("Error: {msg}"), LogLevel::Error);
        } else {
            self.status_message = "Failed".to_string();
            self.error_message = Some(msg.clone());
            self.append_log(format!("Error: {msg}"), LogLevel::Error);
        }
    }

    fn poll_worker(&mut self) {
        while let Ok(msg) = self.worker.rx.try_recv() {
            self.handle_worker_message(msg);
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        if self.mode == AppMode::Encode
            && self.preset.is_stego()
            && self.payload_source == StegoPayloadSource::SecretText
        {
            return;
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first) = dropped.into_iter().next() {
            if first.is_file() {
                self.set_selected_file(first, Some(ctx));
            } else if first.is_dir() {
                self.error_message = Some("Please drop a file, not a folder.".to_string());
            }
        }
    }

    // MARK: - Rendering

    fn render_sidebar(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        active_theme: SeasonalTheme,
        elapsed_secs: f64,
    ) {
        egui::SidePanel::left("sidebar_panel")
            .resizable(true)
            .default_width(250.0)
            .width_range(225.0..=300.0)
            .frame(sidebar_frame(palette))
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .id_salt("sidebar_scroll")
                    .show(ui, |ui| {
                        // Edition header + glowing accent strip
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::splat(9.0), egui::Sense::hover());
                            ui.painter().circle_filled(
                                rect.center(),
                                6.0,
                                with_alpha(palette.accent, 75),
                            );
                            ui.painter()
                                .circle_filled(rect.center(), 3.6, palette.accent);
                            ui.label(
                                RichText::new(active_theme.edition_title())
                                    .size(12.5)
                                    .strong()
                                    .color(palette.accent),
                            );
                        });
                        ui.add_space(4.0);
                        paint_accent_strip(ui, active_theme, elapsed_secs);

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Modes section
                        ui.label(
                            RichText::new("MODES")
                                .size(10.5)
                                .strong()
                                .color(palette.subtle_text),
                        );
                        ui.add_space(3.0);
                        let mut mode_changed = false;
                        for item in AppMode::ALL {
                            let selected = self.mode == item;
                            let fill = if selected {
                                with_alpha(palette.primary, 68)
                            } else {
                                Color32::TRANSPARENT
                            };
                            let border = if selected {
                                with_alpha(palette.primary, 155)
                            } else {
                                Color32::TRANSPARENT
                            };
                            let resp = Frame::new()
                                .fill(fill)
                                .stroke(Stroke::new(1.0_f32, border))
                                .corner_radius(CornerRadius::same(8))
                                .inner_margin(Margin::symmetric(10, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (rect, _) = ui.allocate_exact_size(
                                            Vec2::splat(7.0),
                                            egui::Sense::hover(),
                                        );
                                        if selected {
                                            ui.painter().circle_filled(
                                                rect.center(),
                                                4.5,
                                                with_alpha(palette.primary, 85),
                                            );
                                        }
                                        ui.painter().circle_filled(
                                            rect.center(),
                                            3.0,
                                            if selected {
                                                palette.primary
                                            } else {
                                                palette.subtle_text
                                            },
                                        );
                                        ui.label(
                                            RichText::new(item.label()).size(13.0).strong().color(
                                                if selected {
                                                    Color32::WHITE
                                                } else {
                                                    palette.muted
                                                },
                                            ),
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click());
                            if resp.clicked() && !selected {
                                self.mode = item;
                                mode_changed = true;
                            }
                        }
                        if mode_changed {
                            self.on_mode_changed(ctx);
                        }

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Seasons & Holidays theme picker
                        ui.label(
                            RichText::new("SEASONS & HOLIDAYS")
                                .size(10.5)
                                .strong()
                                .color(palette.subtle_text),
                        );
                        ui.add_space(3.0);

                        let today_theme = SeasonalTheme::for_today();
                        self.render_theme_row(
                            ui,
                            palette,
                            ThemeSelection::Auto,
                            "Auto (Calendar)",
                            &format!("Now: {}", today_theme.display_name()),
                            palette.accent,
                        );
                        for t in SeasonalTheme::SEASONS {
                            self.render_theme_row(
                                ui,
                                palette,
                                ThemeSelection::from_theme(t),
                                t.display_name(),
                                "Season",
                                t.primary(),
                            );
                        }
                        for t in SeasonalTheme::HOLIDAYS {
                            self.render_theme_row(
                                ui,
                                palette,
                                ThemeSelection::from_theme(t),
                                t.display_name(),
                                "Holiday",
                                t.primary(),
                            );
                        }

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(6.0);

                        // Utilities section
                        ui.label(
                            RichText::new("UTILITIES")
                                .size(10.5)
                                .strong()
                                .color(palette.subtle_text),
                        );
                        ui.add_space(4.0);
                        if ui
                            .add_sized(
                                [ui.available_width(), 26.0],
                                egui::Button::new("Neural Models"),
                            )
                            .clicked()
                        {
                            self.show_model_manager = true;
                            spawn_model_list(self.worker.tx.clone(), ctx.clone());
                        }
                        if ui
                            .add_sized(
                                [ui.available_width(), 26.0],
                                egui::Button::new("? How It Works"),
                            )
                            .clicked()
                        {
                            self.show_how_it_works = true;
                        }
                        let btn_label = if self.probing_tools {
                            "Checking Tools…"
                        } else {
                            "Recheck Tools"
                        };
                        if ui
                            .add_enabled(
                                !self.probing_tools,
                                egui::Button::new(btn_label)
                                    .min_size(Vec2::new(ui.available_width(), 26.0)),
                            )
                            .clicked()
                        {
                            self.probing_tools = true;
                            spawn_probe_tools(self.worker.tx.clone(), ctx.clone());
                        }
                        let has_update = self
                            .update_info
                            .as_ref()
                            .map(|i| i.update_available && !self.update_dismissed)
                            .unwrap_or(false);
                        let upd_label = if self.checking_updates {
                            "Checking Updates…"
                        } else if has_update {
                            "● Update Available"
                        } else {
                            "Check Updates"
                        };
                        if ui
                            .add_enabled(
                                !self.checking_updates && !self.updating,
                                egui::Button::new(RichText::new(upd_label).color(if has_update {
                                    palette.accent
                                } else {
                                    Color32::WHITE
                                }))
                                .min_size(Vec2::new(ui.available_width(), 26.0)),
                            )
                            .clicked()
                        {
                            self.checking_updates = true;
                            self.update_manual_check = true;
                            self.update_status_msg = None;
                            spawn_check_updates(self.worker.tx.clone(), ctx.clone());
                        }
                    });
            });
    }

    fn render_theme_row(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        selection: ThemeSelection,
        title: &str,
        subtitle: &str,
        color: Color32,
    ) {
        let selected = self.theme_selection == selection;
        let fill = if selected {
            with_alpha(color, 44)
        } else {
            Color32::TRANSPARENT
        };
        let border = if selected {
            with_alpha(color, 128)
        } else {
            Color32::TRANSPARENT
        };
        let resp = Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    if selected {
                        ui.painter()
                            .circle_filled(rect.center(), 5.0, with_alpha(color, 78));
                    }
                    ui.painter().circle_filled(rect.center(), 3.2, color);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let mut label = RichText::new(title).size(12.0);
                        if selected {
                            label = label.strong().color(Color32::WHITE);
                        }
                        ui.label(label);
                        ui.label(
                            RichText::new(subtitle)
                                .size(10.0)
                                .color(palette.subtle_text),
                        );
                    });
                });
            })
            .response
            .interact(egui::Sense::click());
        if resp.clicked() && !selected {
            self.theme_selection = selection;
            theme::save_theme_selection(selection);
        }
    }

    fn render_header(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
        active_theme: SeasonalTheme,
    ) {
        glass_card_frame(palette, palette.accent).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // Glowing mode emblem box (matches macOS/usbtest driveHeaderCard)
                let glyph = match self.mode {
                    AppMode::Encode => "⬆",
                    AppMode::Decode => "⬇",
                    AppMode::Inspect => "ℹ",
                };
                Frame::new()
                    .fill(with_alpha(palette.accent, 36))
                    .stroke(Stroke::new(1.0_f32, with_alpha(palette.accent, 118)))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(glyph)
                                .size(22.0)
                                .strong()
                                .color(palette.accent),
                        );
                    });

                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("VideoEncode").size(20.0).strong());
                        glass_badge(ui, active_theme.display_name(), palette.primary);
                    });
                    ui.label(
                        RichText::new(
                            "Lossless packer, YouTube-resilient encoder & video steganography",
                        )
                        .size(12.0)
                        .color(palette.muted),
                    );
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if self.mode == AppMode::Encode {
                        let is_sei = self.preset.is_stego_sei();
                        if let Some(cap) = self.refresh_capacity_for_preset(self.preset) {
                            let text = if is_sei {
                                "1–10+ MB/s".to_string()
                            } else {
                                Formatters::bps(cap.total_bps)
                            };
                            glass_badge(ui, &text, palette.glow);
                        }
                    }
                });
            });

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            self.render_tool_status_row(ui, palette);
        });

        self.render_update_banner(ui, ctx, palette);

        if !self.tools_report.all_required_available() {
            ui.add_space(6.0);
            tinted_banner_frame(palette.warn_bg, palette.orange).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("⚠ External tools missing on PATH:")
                            .size(12.0)
                            .strong()
                            .color(palette.orange),
                    );
                });
                if !self.tools_report.ffmpeg.available {
                    ui.label(
                        RichText::new(format!(
                            "• ffmpeg — {}",
                            self.tools_report.ffmpeg.install_hint
                        ))
                        .size(11.5),
                    );
                }
                if !self.tools_report.ffprobe.available {
                    ui.label(
                        RichText::new(format!(
                            "• ffprobe — {}",
                            self.tools_report.ffprobe.install_hint
                        ))
                        .size(11.5),
                    );
                }
            });
        }
    }

    fn render_tool_status_row(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal_wrapped(|ui| {
            let tool_pill = |ui: &mut Ui, name: &str, ok: bool, optional: bool| {
                let (label, color) = if ok {
                    (format!("✓ {name}"), palette.green)
                } else if optional {
                    (format!("○ {name} (URLs)"), palette.muted)
                } else {
                    (format!("✗ {name} missing"), palette.red)
                };
                pill_badge(ui, &label, palette.pill_bg, color);
            };

            tool_pill(ui, "ffmpeg", self.tools_report.ffmpeg.available, false);
            tool_pill(ui, "ffprobe", self.tools_report.ffprobe.available, false);
            tool_pill(ui, "yt-dlp", self.tools_report.yt_dlp.available, true);
            if let Some(hw) = self.tools_report.hw_encoder.as_deref() {
                let label = format!(
                    "⚡ {}",
                    videoencode_core::tools::hw_encoder_display_name(hw)
                );
                pill_badge(ui, &label, palette.pill_bg, palette.green);
            }
        });
    }

    fn render_update_banner(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        let show_available = self
            .update_info
            .as_ref()
            .map(|i| i.update_available && !self.update_dismissed)
            .unwrap_or(false);
        let has_status = self.update_status_msg.is_some();
        if !show_available && !self.updating && !has_status {
            return;
        }

        ui.add_space(4.0);
        let (bg, border, title_color) = if self.update_status_is_error {
            (palette.err_bg, palette.red, palette.red)
        } else if show_available || self.updating {
            (palette.pill_bg, palette.accent, palette.accent)
        } else {
            (palette.pill_bg, palette.green, palette.green)
        };

        tinted_banner_frame(bg, border).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(info) = self
                .update_info
                .clone()
                .filter(|i| i.update_available && (!self.update_dismissed || self.updating))
            {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Update {} available (current v{})",
                            info.latest_version, info.current_version
                        ))
                        .size(12.0)
                        .strong()
                        .color(title_color),
                    );
                    if self.updating {
                        if ui.button("Cancel").clicked() {
                            if let Some(cancel) = &self.update_cancel {
                                cancel.cancel();
                            }
                        }
                    } else {
                        if ui
                            .add_enabled(
                                !self.is_working,
                                egui::Button::new("Update & Restart").small(),
                            )
                            .clicked()
                        {
                            let cancel = CancelToken::new();
                            self.updating = true;
                            self.update_progress_pct = 0.0;
                            self.update_status_is_error = false;
                            self.update_status_msg =
                                Some("Starting update download...".to_string());
                            self.update_cancel = Some(cancel.clone());
                            spawn_install_update(
                                self.worker.tx.clone(),
                                ctx.clone(),
                                info.clone(),
                                cancel,
                            );
                        }
                        if !info.release_url.is_empty()
                            && ui.add(egui::Button::new("Release Notes").small()).clicked()
                        {
                            ctx.open_url(egui::OpenUrl::new_tab(info.release_url));
                        }
                        if ui.add(egui::Button::new("Dismiss").small()).clicked() {
                            self.update_dismissed = true;
                            self.update_status_msg = None;
                        }
                    }
                });
                if self.updating {
                    ui.add(egui::ProgressBar::new(self.update_progress_pct).show_percentage());
                }
            }
            if let Some(msg) = self.update_status_msg.clone() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(msg)
                            .size(11.5)
                            .color(if self.update_status_is_error {
                                palette.red
                            } else {
                                palette.muted
                            }),
                    );
                    if !self.updating && !show_available && ui.small_button("Dismiss").clicked() {
                        self.update_status_msg = None;
                    }
                });
            }
        });
    }

    fn render_stego_payload_section(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
    ) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Hidden Payload").size(13.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                for src in [StegoPayloadSource::SecretText, StegoPayloadSource::File] {
                    if ui
                        .selectable_label(self.payload_source == src, src.label())
                        .clicked()
                    {
                        self.payload_source = src;
                    }
                }
            });
        });

        if self.payload_source == StegoPayloadSource::File {
            self.render_drop_zone(ui, ctx, palette);
        } else {
            Frame::new()
                .fill(palette.input_bg)
                .stroke(Stroke::new(1.0_f32, palette.card_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(6))
                .show(ui, |ui| {
                    ScrollArea::vertical()
                        .id_salt("secret_text_scroll")
                        .max_height(130.0)
                        .show(ui, |ui| {
                            ui.add(
                                TextEdit::multiline(&mut self.secret_text)
                                    .font(egui::TextStyle::Monospace)
                                    .desired_rows(5)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("Type or paste your secret message here…")
                                    .frame(false),
                            );
                        });
                });
            ui.label(
                RichText::new(format!(
                    "{} UTF-8 bytes • Auto-compressed before embedding",
                    Formatters::comma_u64(self.secret_text.len() as u64)
                ))
                .size(11.0)
                .color(palette.muted),
            );
        }

        ui.add_space(4.0);
        self.render_cover_video_row(ui, palette);
    }

    fn render_cover_video_row(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Cover Video").size(12.5).strong());

            let display_text = if let Some(cover) = &self.cover_video_path {
                let size_label = self
                    .cover_video_size
                    .map(|s| format!(" ({})", Formatters::bytes(s)))
                    .unwrap_or_default();
                format!("{}{}", file_name_str(cover), size_label)
            } else {
                "Required — choose an existing .mp4 / .mov / .mkv video".to_string()
            };
            let text_color = if self.cover_video_path.is_some() {
                ui.visuals().text_color()
            } else {
                palette.muted
            };

            let reserve_buttons = if self.cover_video_path.is_some() {
                115.0
            } else {
                86.0
            };
            let box_w = (ui.available_width() - reserve_buttons).max(120.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.card_border))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_min_width(box_w);
                    ui.set_max_width(box_w);
                    ui.add(
                        egui::Label::new(
                            RichText::new(display_text)
                                .monospace()
                                .size(11.5)
                                .color(text_color),
                        )
                        .truncate(),
                    );
                });

            if ui.button("Choose…").clicked() {
                self.choose_cover_video();
            }
            if self.cover_video_path.is_some() && ui.button("✕").on_hover_text("Clear").clicked()
            {
                self.cover_video_path = None;
                self.cover_video_size = None;
                self.output_path = None;
            }
        });

        let hint = if self.preset.is_stego_sei() {
            "Must be H.264 or HEVC. Video & audio streams are copied untouched (zero quality loss)."
        } else {
            "Audio is copied untouched; luma frames are lightly modified to survive re-encoding."
        };
        ui.label(RichText::new(hint).size(11.0).color(palette.subtle_text));
    }

    fn render_drop_zone(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        let is_hovered = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let border_color = if is_hovered {
            palette.accent
        } else {
            palette.card_border
        };
        let fill_color = if is_hovered {
            Color32::from_rgba_unmultiplied(
                palette.accent.r(),
                palette.accent.g(),
                palette.accent.b(),
                26,
            )
        } else {
            palette.card_bg
        };

        let resp = Frame::new()
            .fill(fill_color)
            .stroke(Stroke::new(
                if is_hovered { 2.0_f32 } else { 1.0_f32 },
                border_color,
            ))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::symmetric(16, 16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let icon_glyph = if self.selected_file.is_none() {
                        "📄+"
                    } else if self.mode == AppMode::Encode {
                        "📄"
                    } else {
                        "🎬"
                    };
                    ui.label(RichText::new(icon_glyph).size(26.0).color(if is_hovered {
                        palette.accent
                    } else {
                        palette.muted
                    }));

                    if let Some(file) = &self.selected_file {
                        ui.label(RichText::new(file_name_str(file)).size(14.5).strong());
                        if let Some(size) = self.selected_file_size {
                            ui.label(
                                RichText::new(Formatters::bytes_with_exact(size))
                                    .size(11.5)
                                    .color(palette.muted),
                            );
                        }
                    } else {
                        ui.label(
                            RichText::new(self.drop_prompt())
                                .size(12.5)
                                .color(palette.muted),
                        );
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let btn_w = if self.selected_file.is_some() {
                            160.0
                        } else {
                            104.0
                        };
                        let pad = ((ui.available_width() - btn_w) * 0.5).max(0.0);
                        ui.add_space(pad);
                        if ui.button("Choose File…").clicked() {
                            self.choose_input_file(ctx);
                        }
                        if self.selected_file.is_some() && ui.button("Clear").clicked() {
                            self.clear_selection();
                        }
                    });
                });
            })
            .response;

        if is_hovered {
            ui.painter().rect_stroke(
                resp.rect,
                CornerRadius::same(12),
                Stroke::new(2.0_f32, palette.accent),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn render_youtube_url_section(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("🔗 URL").size(12.0).color(palette.muted));
            let prev = self.youtube_url_text.clone();
            let clear_w = if self.youtube_url_text.is_empty() {
                0.0
            } else {
                32.0
            };
            let te = ui.add_sized(
                [(ui.available_width() - clear_w).max(120.0), 24.0],
                TextEdit::singleline(&mut self.youtube_url_text)
                    .hint_text("Or paste YouTube URL (https://youtube.com/watch?v=…)"),
            );
            if self.youtube_url_text != prev && !self.trimmed_url().is_empty() {
                self.selected_file = None;
                self.selected_file_size = None;
            }
            if te.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                && self.has_valid_url()
                && !self.is_working
            {
                let url = self.trimmed_url().to_string();
                match self.mode {
                    AppMode::Inspect => self.start_inspect(ctx, url.clone(), url),
                    AppMode::Decode => self.start_decode(ctx),
                    AppMode::Encode => {}
                }
            }
            if !self.youtube_url_text.is_empty()
                && ui.button("✕").on_hover_text("Clear URL").clicked()
            {
                self.youtube_url_text.clear();
            }
        });

        if self.has_valid_url() && !self.tools_report.yt_dlp.available {
            ui.label(
                RichText::new(format!(
                    "⚠ yt-dlp not found on PATH — {}",
                    self.tools_report.yt_dlp.install_hint
                ))
                .size(11.0)
                .color(palette.orange),
            );
        }
    }

    fn render_decryption_section(&mut self, ui: &mut Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            let key_label = if self.has_secret() {
                "🔑 Stego Key"
            } else {
                "Stego Key"
            };
            ui.label(RichText::new(key_label).size(12.0).color(palette.muted));

            let has_kf = self.keyfile_path.is_some();
            let btn_reserve = if has_kf { 130.0 } else { 90.0 };
            let field_w = (ui.available_width() - btn_reserve).max(120.0);
            ui.add_enabled(
                !has_kf,
                TextEdit::singleline(&mut self.password_text)
                    .password(true)
                    .desired_width(field_w)
                    .hint_text("Optional passphrase (encrypted stego videos only)"),
            );

            let kf_label = self
                .keyfile_path
                .as_deref()
                .map(file_name_str)
                .unwrap_or_else(|| "Keyfile…".to_string());
            if ui.button(kf_label).clicked() {
                self.choose_keyfile();
            }
            if has_kf && ui.button("✕").on_hover_text("Clear keyfile").clicked() {
                self.keyfile_path = None;
            }
        });
        ui.label(
            RichText::new(
                "Only needed if the hidden payload was encrypted. Raw and YouTube videos leave this blank.",
            )
            .size(11.0)
            .color(palette.subtle_text),
        );
    }

    fn render_encryption_section(&mut self, ui: &mut Ui, palette: &Palette) {
        card_frame(palette).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (title, color) = if self.has_secret() {
                    ("🔒 Encryption (AES-256-GCM)", palette.green)
                } else {
                    ("🔓 Encryption (AES-256-GCM)", ui.visuals().text_color())
                };
                ui.label(RichText::new(title).size(12.5).strong().color(color));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Generate Keyfile…").clicked() {
                        self.run_keygen();
                    }
                });
            });

            ui.horizontal(|ui| {
                let has_kf = self.keyfile_path.is_some();
                let btn_reserve = if has_kf { 140.0 } else { 95.0 };
                let field_w = (ui.available_width() - btn_reserve).max(120.0);
                ui.add_enabled(
                    !has_kf,
                    TextEdit::singleline(&mut self.password_text)
                        .password(true)
                        .desired_width(field_w)
                        .hint_text("Passphrase (recommended)"),
                );

                let kf_label = self
                    .keyfile_path
                    .as_deref()
                    .map(file_name_str)
                    .unwrap_or_else(|| "Keyfile…".to_string());
                if ui
                    .button(kf_label)
                    .on_hover_text("Use a 256-bit keyfile instead of a passphrase")
                    .clicked()
                {
                    self.choose_keyfile();
                }
                if has_kf && ui.button("✕").on_hover_text("Clear keyfile").clicked() {
                    self.keyfile_path = None;
                }
            });

            if !self.has_secret() {
                tinted_banner_frame(palette.warn_bg, palette.orange).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(
                            "⚠ No password or keyfile set — payload will be hidden without encryption. Anyone with this tool can extract it.",
                        )
                        .size(11.5)
                        .color(palette.orange),
                    );
                });
            } else {
                let note = if self.keyfile_path.is_some() {
                    "Protected with 256-bit keyfile + AES-256-GCM. Share the keyfile with the recipient over a separate secure channel."
                } else {
                    "Protected with scrypt + AES-256-GCM. Filename & SHA-256 stay encrypted. Share the passphrase separately from the video."
                };
                ui.label(RichText::new(note).size(11.0).color(palette.muted));
            }
        });
    }

    fn render_encode_controls(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        let old_preset = self.preset;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Preset").size(13.0).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                egui::ComboBox::from_id_salt("preset_combo")
                    .width(290.0)
                    .selected_text(self.preset.title())
                    .show_ui(ui, |ui| {
                        ui.label(
                            RichText::new(PresetOption::Max.category())
                                .size(11.0)
                                .strong()
                                .color(palette.muted),
                        );
                        for p in PresetOption::RAW_GROUP {
                            ui.selectable_value(&mut self.preset, p, p.title());
                        }
                        ui.separator();
                        ui.label(
                            RichText::new(PresetOption::Youtube.category())
                                .size(11.0)
                                .strong()
                                .color(palette.muted),
                        );
                        for p in PresetOption::YOUTUBE_GROUP {
                            ui.selectable_value(&mut self.preset, p, p.title());
                        }
                        ui.separator();
                        ui.label(
                            RichText::new(PresetOption::StegoSei.category())
                                .size(11.0)
                                .strong()
                                .color(palette.muted),
                        );
                        for p in PresetOption::STEGO_TIER1_GROUP {
                            ui.selectable_value(&mut self.preset, p, p.title());
                        }
                        ui.separator();
                        ui.label(
                            RichText::new(PresetOption::StegoVideoseal.category())
                                .size(11.0)
                                .strong()
                                .color(palette.muted),
                        );
                        for p in PresetOption::STEGO_TIER2_GROUP {
                            ui.selectable_value(&mut self.preset, p, p.title());
                        }
                    });
            });
        });

        if self.preset != old_preset {
            self.on_preset_changed(old_preset);
        }

        if let Some(mid) = self.preset.model_id() {
            if self.models_report.is_none() {
                spawn_model_list(self.worker.tx.clone(), ui.ctx().clone());
            }
            card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (w_label, rt_label, can_dl) = if let Some(rep) = &self.models_report {
                    let m_opt = rep.models.iter().find(|m| m.id == mid);
                    let wl = match m_opt.map(|m| m.weight_status) {
                        Some(WeightStatus::CachedVerified) => "Weights: Verified ✓".to_string(),
                        Some(WeightStatus::CorruptMismatch) => "Weights: Corrupt ✗".to_string(),
                        _ => "Weights: Not downloaded".to_string(),
                    };
                    let rl = if rep.runtime.ready {
                        format!(
                            "Runtime: PyTorch {} ({})",
                            rep.runtime.torch_version.as_deref().unwrap_or("?"),
                            rep.runtime.device.as_deref().unwrap_or("cpu")
                        )
                    } else {
                        "Runtime: Missing PyTorch".to_string()
                    };
                    let need_dl = m_opt
                        .map(|m| m.weight_status != WeightStatus::CachedVerified)
                        .unwrap_or(true);
                    (wl, rl, need_dl)
                } else {
                    (
                        "Weights: Checking…".to_string(),
                        "Runtime: Checking…".to_string(),
                        false,
                    )
                };
                ui.horizontal_wrapped(|ui| {
                    pill_badge(ui, &w_label, palette.pill_bg, ui.visuals().text_color());
                    pill_badge(ui, &rt_label, palette.pill_bg, ui.visuals().text_color());
                    if can_dl && !self.model_busy && ui.small_button("Download Model").clicked() {
                        let cancel = CancelToken::new();
                        self.model_cancel = Some(cancel.clone());
                        self.model_busy = true;
                        self.model_progress_pct = 0.0;
                        spawn_model_download(
                            self.worker.tx.clone(),
                            ui.ctx().clone(),
                            mid.to_string(),
                            false,
                            cancel,
                        );
                    }
                    if ui.small_button("Manage Models…").clicked() {
                        self.show_model_manager = true;
                        spawn_model_list(self.worker.tx.clone(), ui.ctx().clone());
                    }
                });
                if let Some(rep) = &self.models_report {
                    if !rep.runtime.ready {
                        ui.label(
                            RichText::new(format!("Setup: {}", rep.runtime.setup_command))
                                .monospace()
                                .size(10.0)
                                .color(palette.muted),
                        );
                    }
                }
            });
        }

        ui.label(
            RichText::new(self.preset.subtitle())
                .size(11.5)
                .color(palette.muted),
        );

        if !self.preset.is_stego_sei() {
            if let Some(cap) = self.refresh_capacity_for_preset(self.preset) {
                ui.label(
                    RichText::new(format!(
                        "Per frame: {} video + {} audio  •  {}",
                        Formatters::bytes(cap.v_frame_bytes),
                        Formatters::bytes(cap.a_frame_bytes),
                        Formatters::rate_bytes_per_sec(cap.total_bytes_per_sec as f64)
                    ))
                    .size(11.0)
                    .color(palette.subtle_text),
                );
            }
        }

        card_frame(palette).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::CollapsingHeader::new(RichText::new("How this preset works").size(12.0).strong())
                .id_salt("preset_explanation_header")
                .default_open(self.show_preset_explanation)
                .show(ui, |ui| {
                    ui.label(RichText::new(self.preset.how_it_works()).size(11.5));
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "↻ Survives re-encode: {}",
                                self.preset.survives_reencode()
                            ))
                            .size(11.0)
                            .color(palette.muted),
                        );
                        ui.label(
                            RichText::new(format!("✦ Best for: {}", self.preset.best_for()))
                                .size(11.0)
                                .color(palette.muted),
                        );
                    });
                });
        });

        if self.preset.is_stego() {
            if !self.preset.is_stego_sei() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Frame Repeats").size(12.5).strong());
                    if ui
                        .add_enabled(self.stego_repeats > 1, egui::Button::new("−").small())
                        .clicked()
                    {
                        self.stego_repeats -= 1;
                    }
                    ui.label(
                        RichText::new(format!("{}× redundancy", self.stego_repeats))
                            .monospace()
                            .size(12.0),
                    );
                    if ui
                        .add_enabled(self.stego_repeats < 5, egui::Button::new("+").small())
                        .clicked()
                    {
                        self.stego_repeats += 1;
                    }
                    ui.label(
                        RichText::new("Extra copies protect against dropped/corrupt frames")
                            .size(11.0)
                            .color(palette.subtle_text),
                    );
                });
            }
            self.render_encryption_section(ui, palette);
        }

        let placeholder = self.default_output_placeholder();
        let mut choose_clicked = false;
        self.render_output_picker_row(ui, palette, "Output", &placeholder, &mut choose_clicked);
        if choose_clicked {
            self.choose_encode_output();
        }

        ui.add_space(4.0);
        let enabled = self.can_start_encode() && !self.is_working;
        let btn = egui::Button::new(
            RichText::new(self.encode_button_title())
                .size(13.5)
                .strong()
                .color(if enabled {
                    Color32::from_rgb(10, 14, 18)
                } else {
                    palette.muted
                }),
        )
        .fill(if enabled {
            palette.primary
        } else {
            palette.pill_bg
        })
        .min_size(Vec2::new(ui.available_width(), 36.0));
        if ui.add_enabled(enabled, btn).clicked() {
            self.start_encode(ctx);
        }
    }

    fn render_decode_controls(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        let placeholder = if self.has_valid_url() {
            "~/Downloads (original filename)"
        } else if let Some(file) = &self.selected_file {
            if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
                let _ = parent;
                "Same folder as video (original filename)"
            } else {
                "Original embedded filename"
            }
        } else {
            "Original embedded filename"
        };

        let mut choose_clicked = false;
        self.render_output_picker_row(ui, palette, "Output", placeholder, &mut choose_clicked);
        if choose_clicked {
            self.choose_decode_output_folder();
        }

        ui.checkbox(&mut self.overwrite_existing, "Overwrite existing file");

        ui.add_space(4.0);
        let enabled = self.has_decode_or_inspect_source() && !self.is_working;
        let btn_title = if self.has_valid_url() {
            "Download, Decode & Verify"
        } else {
            "Decode & Verify"
        };
        let btn = egui::Button::new(RichText::new(btn_title).size(13.5).strong().color(
            if enabled {
                Color32::from_rgb(10, 14, 18)
            } else {
                palette.muted
            },
        ))
        .fill(if enabled {
            palette.primary
        } else {
            palette.pill_bg
        })
        .min_size(Vec2::new(ui.available_width(), 36.0));
        if ui.add_enabled(enabled, btn).clicked() {
            self.start_decode(ctx);
        }
    }

    fn render_inspect_controls(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        ui.horizontal(|ui| {
            let caption = if self.has_valid_url() {
                "Downloads stream temporarily to inspect embedded metadata without extracting."
            } else {
                "Safely reads embedded metadata & verifies encryption without writing any files."
            };
            ui.label(RichText::new(caption).size(11.5).color(palette.muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if self.has_valid_url() {
                    "Inspect URL"
                } else {
                    "Refresh"
                };
                let enabled = self.has_decode_or_inspect_source() && !self.is_working;
                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                    if let Some(file) = self.selected_file.clone() {
                        let name = file_name_str(&file);
                        self.start_inspect(ctx, file.to_string_lossy().into_owned(), name);
                    } else if self.has_valid_url() {
                        let url = self.trimmed_url().to_string();
                        self.start_inspect(ctx, url.clone(), url);
                    }
                }
            });
        });
    }

    fn render_output_picker_row(
        &self,
        ui: &mut Ui,
        palette: &Palette,
        label: &str,
        placeholder: &str,
        choose_clicked: &mut bool,
    ) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(label).size(12.5).strong());
            let (text, color) = match &self.output_path {
                Some(p) => (p.display().to_string(), ui.visuals().text_color()),
                None => (placeholder.to_string(), palette.muted),
            };
            let box_w = (ui.available_width() - 88.0).max(120.0);
            Frame::new()
                .fill(palette.card_bg)
                .stroke(Stroke::new(1.0_f32, palette.card_border))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.set_min_width(box_w);
                    ui.set_max_width(box_w);
                    ui.add(
                        egui::Label::new(RichText::new(text).monospace().size(11.5).color(color))
                            .truncate(),
                    );
                });
            if ui.button("Choose…").clicked() {
                *choose_clicked = true;
            }
        });
    }

    fn render_status_section(&mut self, ui: &mut Ui, ctx: &egui::Context, palette: &Palette) {
        if self.is_working {
            self.render_progress_card(ui, palette);
        } else if let Some(err) = &self.error_message {
            tinted_banner_frame(palette.err_bg, palette.red).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("⚠ Error").strong().color(palette.red));
                });
                ui.add(egui::Label::new(RichText::new(err).size(12.0).color(palette.red)).wrap());
            });
        } else {
            match self.mode {
                AppMode::Encode => {
                    if let Some(res) = self.encode_result.clone() {
                        self.render_encode_result_card(ui, ctx, palette, &res);
                    }
                }
                AppMode::Decode => {
                    if let Some(res) = self.decode_result.clone() {
                        self.render_decode_result_card(ui, ctx, palette, &res);
                    }
                }
                AppMode::Inspect => {
                    if let Some(res) = self.inspect_result.clone() {
                        self.render_inspect_result_card(ui, ctx, palette, &res);
                    }
                }
            }
        }
    }

    fn render_progress_card(&mut self, ui: &mut Ui, palette: &Palette) {
        card_frame(palette).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let msg = self
                    .progress_event
                    .as_ref()
                    .map(|p| p.message.as_str())
                    .unwrap_or(self.status_message.as_str());
                ui.label(RichText::new(msg).size(13.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Cancel").clicked() {
                        self.append_log("Cancel requested…", LogLevel::Info);
                        if let Some(cancel) = &self.active_cancel {
                            cancel.cancel();
                        }
                    }
                    if let Some(pct) = self.progress_event.as_ref().and_then(|p| p.percent) {
                        ui.label(
                            RichText::new(format!("{pct:.0}%"))
                                .size(12.0)
                                .strong()
                                .color(palette.muted),
                        );
                    }
                });
            });

            if let Some(pct) = self.progress_event.as_ref().and_then(|p| p.percent) {
                let frac = (pct as f32 / 100.0).clamp(0.0, 1.0);
                ui.add(egui::ProgressBar::new(frac).animate(true));
            } else {
                ui.add(egui::Spinner::new());
            }

            ui.horizontal(|ui| {
                if let Some(ev) = &self.progress_event {
                    if let (Some(frame), Some(total)) = (ev.frame, ev.total_frames) {
                        ui.label(
                            RichText::new(format!("Frame {frame}/{total}"))
                                .size(11.0)
                                .color(palette.muted),
                        );
                    }
                    if let Some(rate) = ev.throughput_bytes_per_sec {
                        if rate > 0.0 {
                            ui.label(
                                RichText::new(Formatters::rate_bytes_per_sec(rate))
                                    .size(11.0)
                                    .color(palette.muted),
                            );
                        }
                    }
                    if let (Some(done), Some(total)) = (ev.bytes_done, ev.total_bytes) {
                        if total > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} / {}",
                                    Formatters::bytes(done),
                                    Formatters::bytes(total)
                                ))
                                .size(11.0)
                                .color(palette.muted),
                            );
                        }
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "Elapsed {}",
                            Formatters::clock(self.elapsed_seconds)
                        ))
                        .size(11.0)
                        .color(palette.muted),
                    );
                });
            });
        });
    }

    fn render_result_card_header(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
        title: &str,
        reveal_path: &Path,
        sha256: &str,
    ) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("✓ {title}"))
                    .size(13.5)
                    .strong()
                    .color(palette.green),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let reveal_label = if cfg!(target_os = "windows") {
                    "Show in Explorer"
                } else if cfg!(target_os = "macos") {
                    "Reveal in Finder"
                } else {
                    "Open Folder"
                };
                if !is_valid_url(&reveal_path.to_string_lossy())
                    && ui.small_button(reveal_label).clicked()
                {
                    if let Err(e) = reveal_in_file_manager(reveal_path) {
                        self.append_log(format!("Could not open folder: {e}"), LogLevel::Error);
                    }
                }

                let copied = self
                    .copied_sha_until
                    .map(|t| Instant::now() < t)
                    .unwrap_or(false);
                if ui
                    .small_button(if copied { "Copied" } else { "Copy SHA-256" })
                    .clicked()
                {
                    ctx.copy_text(sha256.to_string());
                    self.copied_sha_until = Some(Instant::now() + Duration::from_secs(2));
                }
            });
        });
        ui.separator();
    }

    fn render_encode_result_card(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
        res: &EncodeResult,
    ) {
        glass_card_frame(palette, palette.primary).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let title = if res.stego_mode.is_some() {
                "Hidden Inside Cover Video"
            } else {
                "Encoded Successfully"
            };
            self.render_result_card_header(
                ui,
                ctx,
                palette,
                title,
                Path::new(&res.output_path),
                &res.sha256_hex,
            );
            ui.columns(3, |cols| {
                metric_tile(
                    &mut cols[0],
                    palette,
                    "Output Size",
                    &Formatters::bytes(res.output_size),
                    &format!("{} B", Formatters::comma_u64(res.output_size)),
                    palette.primary,
                );
                metric_tile(
                    &mut cols[1],
                    palette,
                    "Bitrate",
                    &Formatters::bps(res.total_bps),
                    &format!("{} frame(s)", res.frames),
                    palette.glow,
                );
                metric_tile(
                    &mut cols[2],
                    palette,
                    "Elapsed",
                    &Formatters::seconds(res.elapsed_sec),
                    &format!("{} media", Formatters::seconds(res.duration_sec)),
                    palette.accent,
                );
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            egui::Grid::new("encode_result_grid")
                .num_columns(2)
                .spacing([12.0, 5.0])
                .show(ui, |ui| {
                    kv_row(
                        ui,
                        palette,
                        "Output File",
                        &file_name_str(Path::new(&res.output_path)),
                        false,
                    );
                    kv_row(
                        ui,
                        palette,
                        "Output Size",
                        &Formatters::bytes_with_exact(res.output_size),
                        false,
                    );
                    if let Some(stego_mode) = &res.stego_mode {
                        let enc_text = if res.encrypted == Some(true) {
                            "AES-256-GCM Encrypted"
                        } else {
                            "Unencrypted (warning)"
                        };
                        let comp = res.compression.as_deref().unwrap_or("none");
                        kv_row(
                            ui,
                            palette,
                            "Stego Mode",
                            &format!("{stego_mode}  •  {enc_text}"),
                            false,
                        );
                        kv_row(
                            ui,
                            palette,
                            "Compression",
                            &format!(
                                "{comp}  ({} → {})",
                                Formatters::bytes(res.input_size),
                                Formatters::bytes(res.stored_size.unwrap_or(res.input_size))
                            ),
                            false,
                        );
                    } else {
                        kv_row(
                            ui,
                            palette,
                            "Payload Split",
                            &format!(
                                "Video {}  |  Audio {}",
                                Formatters::bytes(res.video_payload_bytes),
                                Formatters::bytes(res.audio_payload_bytes)
                            ),
                            false,
                        );
                    }
                    kv_row(
                        ui,
                        palette,
                        "Frames / Duration",
                        &format!(
                            "{} frames  •  {}",
                            res.frames,
                            Formatters::seconds(res.duration_sec)
                        ),
                        false,
                    );
                    kv_row(
                        ui,
                        palette,
                        "Bitrate",
                        &format!(
                            "{}  (elapsed {})",
                            Formatters::bps(res.total_bps),
                            Formatters::seconds(res.elapsed_sec)
                        ),
                        false,
                    );
                    kv_row(ui, palette, "SHA-256", &res.sha256_hex, true);
                });
        });
    }

    fn render_decode_result_card(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
        res: &DecodeResult,
    ) {
        glass_card_frame(palette, palette.primary).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let title = if res.encrypted == Some(true) {
                "Decrypted & SHA-256 Verified"
            } else {
                "Decoded & SHA-256 Verified"
            };
            self.render_result_card_header(
                ui,
                ctx,
                palette,
                title,
                Path::new(&res.output_path),
                &res.sha256_hex,
            );
            ui.columns(3, |cols| {
                metric_tile(
                    &mut cols[0],
                    palette,
                    "Restored Size",
                    &Formatters::bytes(res.file_size),
                    &format!("{} B", Formatters::comma_u64(res.file_size)),
                    palette.primary,
                );
                metric_tile(
                    &mut cols[1],
                    palette,
                    "Frames Read",
                    &res.frames_read.to_string(),
                    res.stego_mode.as_deref().unwrap_or("stream"),
                    palette.glow,
                );
                metric_tile(
                    &mut cols[2],
                    palette,
                    "Elapsed",
                    &Formatters::seconds(res.elapsed_sec),
                    "SHA-256 verified",
                    palette.accent,
                );
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            egui::Grid::new("decode_result_grid")
                .num_columns(2)
                .spacing([12.0, 5.0])
                .show(ui, |ui| {
                    kv_row(
                        ui,
                        palette,
                        "Restored File",
                        &file_name_str(Path::new(&res.output_path)),
                        false,
                    );
                    kv_row(
                        ui,
                        palette,
                        "Size",
                        &Formatters::bytes_with_exact(res.file_size),
                        false,
                    );
                    if let Some(stego_mode) = &res.stego_mode {
                        let enc_text = if res.encrypted == Some(true) {
                            "AES-256-GCM VERIFIED"
                        } else {
                            "Unencrypted"
                        };
                        let comp = res.compression.as_deref().unwrap_or("none");
                        kv_row(
                            ui,
                            palette,
                            "Stego Security",
                            &format!("{stego_mode}  •  {enc_text}  •  comp={comp}"),
                            false,
                        );
                    }
                    if let Some(preview) = &res.text_preview {
                        if !preview.is_empty() {
                            kv_row(ui, palette, "Text Preview", preview, true);
                        }
                    }
                    kv_row(
                        ui,
                        palette,
                        "Frames Read",
                        &format!(
                            "{}  (elapsed {})",
                            res.frames_read,
                            Formatters::seconds(res.elapsed_sec)
                        ),
                        false,
                    );
                    if let Some(fixed) = res.rs_corrected_bytes {
                        let dupes = res.duplicate_frames_skipped.unwrap_or(0);
                        let corrupt = res.corrupt_frames_skipped.unwrap_or(0);
                        kv_row(
                            ui,
                            palette,
                            "FEC Repaired",
                            &format!(
                                "{} B  (dupes skipped: {dupes}, corrupt: {corrupt})",
                                Formatters::comma_u64(fixed as u64)
                            ),
                            false,
                        );
                    }
                    kv_row(
                        ui,
                        palette,
                        "Source Stream",
                        &format!(
                            "{}×{} @ {} fps {}",
                            res.stream.width, res.stream.height, res.stream.fps, res.stream.pix_fmt
                        ),
                        false,
                    );
                    kv_row(ui, palette, "SHA-256", &res.sha256_hex, true);
                });
        });
    }

    fn render_inspect_result_card(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        palette: &Palette,
        res: &InspectResult,
    ) {
        glass_card_frame(palette, palette.primary).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let title = if res.stego_mode.is_some() {
                "Stego Payload Verified (Nothing Written)"
            } else {
                "Container & Payload Header"
            };
            self.render_result_card_header(
                ui,
                ctx,
                palette,
                title,
                Path::new(&res.stream.video_path),
                &res.header.sha256_hex,
            );
            ui.columns(3, |cols| {
                metric_tile(
                    &mut cols[0],
                    palette,
                    "Payload Size",
                    &Formatters::bytes(res.header.file_size),
                    &format!("{} B", Formatters::comma_u64(res.header.file_size)),
                    palette.primary,
                );
                metric_tile(
                    &mut cols[1],
                    palette,
                    "Resolution",
                    &format!("{}×{}", res.stream.width, res.stream.height),
                    &format!("@ {} fps", res.stream.fps),
                    palette.glow,
                );
                metric_tile(
                    &mut cols[2],
                    palette,
                    "Container",
                    &Formatters::bytes(res.stream.file_size_bytes),
                    res.stego_mode.as_deref().unwrap_or("raw/sync"),
                    palette.accent,
                );
            });
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);
            egui::Grid::new("inspect_result_grid")
                .num_columns(2)
                .spacing([12.0, 5.0])
                .show(ui, |ui| {
                    kv_row(ui, palette, "Original Name", &res.header.filename, false);
                    kv_row(
                        ui,
                        palette,
                        "Payload Size",
                        &Formatters::bytes_with_exact(res.header.file_size),
                        false,
                    );
                    if let Some(stego_mode) = &res.stego_mode {
                        let enc_text = if res.encrypted == Some(true) {
                            "AES-256-GCM VERIFIED"
                        } else {
                            "Unencrypted"
                        };
                        let comp = res.compression.as_deref().unwrap_or("none");
                        kv_row(
                            ui,
                            palette,
                            "Stego Mode",
                            &format!("{stego_mode}  •  {enc_text}  •  comp={comp}"),
                            false,
                        );
                    }
                    kv_row(
                        ui,
                        palette,
                        "Video Stream",
                        &format!(
                            "{}×{} @ {} fps • {} ({})",
                            res.stream.width,
                            res.stream.height,
                            res.stream.fps,
                            res.stream.pix_fmt,
                            res.stream.vcodec.as_deref().unwrap_or("unknown")
                        ),
                        false,
                    );
                    kv_row(
                        ui,
                        palette,
                        "Audio Stream",
                        &format!(
                            "{} Hz • {} ch • {}",
                            res.stream.sample_rate, res.stream.channels, res.stream.pcm_fmt
                        ),
                        false,
                    );
                    kv_row(
                        ui,
                        palette,
                        "Container Size",
                        &Formatters::bytes(res.stream.file_size_bytes),
                        false,
                    );
                    kv_row(ui, palette, "SHA-256", &res.header.sha256_hex, true);
                });
        });
    }

    fn render_log_panel(&mut self, ctx: &egui::Context, palette: &Palette) {
        egui::TopBottomPanel::bottom("activity_log_panel")
            .resizable(false)
            .frame(
                Frame::new()
                    .fill(palette.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, with_alpha(Color32::WHITE, 26)))
                    .inner_margin(Margin::symmetric(12, 6)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Activity Log ({})", self.logs.len()))
                            .size(11.5)
                            .strong()
                            .color(palette.accent),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add_enabled(!self.logs.is_empty(), egui::Button::new("Clear").small())
                            .clicked()
                        {
                            self.logs.clear();
                        }
                        let copied = self
                            .copied_log_until
                            .map(|t| Instant::now() < t)
                            .unwrap_or(false);
                        if ui
                            .add_enabled(
                                !self.logs.is_empty(),
                                egui::Button::new(if copied { "Copied" } else { "Copy" }).small(),
                            )
                            .clicked()
                        {
                            let text = self
                                .logs
                                .iter()
                                .map(|e| format!("[{}] {}", e.time_string, e.message))
                                .collect::<Vec<_>>()
                                .join("\n");
                            ctx.copy_text(text);
                            self.copied_log_until = Some(Instant::now() + Duration::from_secs(2));
                        }
                    });
                });

                Frame::new()
                    .fill(palette.log_bg)
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ScrollArea::vertical()
                            .id_salt("activity_log_scroll")
                            .min_scrolled_height(105.0)
                            .max_height(105.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if self.logs.is_empty() {
                                    ui.label(
                                        RichText::new(
                                            "No activity yet. Drop a file or run an operation.",
                                        )
                                        .monospace()
                                        .size(11.0)
                                        .color(palette.subtle_text),
                                    );
                                } else {
                                    for entry in &self.logs {
                                        let color = match entry.level {
                                            LogLevel::Info => ui.visuals().text_color(),
                                            LogLevel::Progress => palette.muted,
                                            LogLevel::Success => palette.green,
                                            LogLevel::Error => palette.red,
                                        };
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                RichText::new(&entry.time_string)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(palette.subtle_text),
                                            );
                                            ui.label(
                                                RichText::new(&entry.message)
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(color),
                                            );
                                        });
                                    }
                                    if self.scroll_log_to_bottom {
                                        ui.scroll_to_cursor(Some(Align::BOTTOM));
                                        self.scroll_log_to_bottom = false;
                                    }
                                }
                            });
                    });
            });
    }

    fn render_bottom_status_bar(&mut self, ctx: &egui::Context, palette: &Palette) {
        egui::TopBottomPanel::bottom("bottom_status_bar")
            .exact_height(28.0)
            .frame(
                Frame::new()
                    .fill(palette.sidebar_bg)
                    .stroke(Stroke::new(1.0_f32, with_alpha(Color32::WHITE, 26)))
                    .inner_margin(Margin::symmetric(12, 0)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let dot_color = if self.is_working {
                        palette.accent
                    } else if self.error_message.is_some() {
                        palette.red
                    } else {
                        palette.green
                    };
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                    ui.painter().circle_filled(rect.center(), 3.8, dot_color);

                    let bar_text = if self.is_working {
                        if let Some(ev) = &self.progress_event {
                            if let Some(rate) = ev.throughput_bytes_per_sec {
                                if rate > 0.0 {
                                    format!(
                                        "{} • {}",
                                        ev.message,
                                        Formatters::rate_bytes_per_sec(rate)
                                    )
                                } else {
                                    ev.message.clone()
                                }
                            } else {
                                ev.message.clone()
                            }
                        } else {
                            self.status_message.clone()
                        }
                    } else if self.error_message.is_some() {
                        "Failed — see details or log".to_string()
                    } else {
                        self.status_message.clone()
                    };

                    let text_color = if self.error_message.is_some() && !self.is_working {
                        palette.red
                    } else {
                        palette.muted
                    };
                    ui.add(
                        egui::Label::new(RichText::new(bar_text).size(11.5).color(text_color))
                            .truncate(),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let log_label = format!("Log ({})", self.logs.len());
                        if ui
                            .selectable_label(self.show_log, RichText::new(log_label).size(11.0))
                            .clicked()
                        {
                            self.show_log = !self.show_log;
                        }
                        if self.is_working || self.elapsed_seconds > 0.0 {
                            ui.label(
                                RichText::new(Formatters::clock(self.elapsed_seconds))
                                    .monospace()
                                    .size(11.0)
                                    .color(palette.subtle_text),
                            );
                        }
                    });
                });
            });
    }

    fn render_model_manager_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        if !self.show_model_manager {
            return;
        }
        let mut open = self.show_model_manager;
        egui::Window::new("Neural Model Manager")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_size([560.0, 380.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Refresh").clicked() {
                        spawn_model_list(self.worker.tx.clone(), ctx.clone());
                    }
                    if ui
                        .add_enabled(!self.model_busy, egui::Button::new("Verify All"))
                        .clicked()
                    {
                        self.model_busy = true;
                        spawn_model_verify(self.worker.tx.clone(), ctx.clone(), None);
                    }
                    if let Some(rep) = &self.models_report {
                        if ui.button("Reveal Cache Folder").clicked() {
                            let _ = reveal_in_file_manager(Path::new(&rep.cache_dir));
                        }
                    }
                });
                ui.separator();
                if let Some(msg) = &self.model_status_msg {
                    ui.label(RichText::new(msg).size(11.5).color(palette.muted));
                }
                if self.model_busy {
                    ui.horizontal(|ui| {
                        ui.add(egui::ProgressBar::new(self.model_progress_pct).show_percentage());
                        if ui.button("Cancel Download").clicked() {
                            if let Some(c) = &self.model_cancel {
                                c.cancel();
                            }
                        }
                    });
                }
                if let Some(rep) = self.models_report.clone() {
                    ui.label(
                        RichText::new(format!("Cache: {}", rep.cache_dir))
                            .size(10.5)
                            .color(palette.subtle_text),
                    );
                    ui.add_space(4.0);
                    let rt_txt = if rep.runtime.ready {
                        format!(
                            "Runtime Ready: PyTorch {} ({})",
                            rep.runtime.torch_version.as_deref().unwrap_or("?"),
                            rep.runtime.device.as_deref().unwrap_or("cpu")
                        )
                    } else {
                        format!("Missing PyTorch Runtime — {}", rep.runtime.setup_command)
                    };
                    ui.label(RichText::new(rt_txt).size(11.0));
                    ui.add_space(8.0);
                    for m in rep.models {
                        card_frame(palette).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{} ({})",
                                            m.display_name, m.license
                                        ))
                                        .strong(),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{} • {} • {:?}",
                                            m.format,
                                            Formatters::bytes(m.size_bytes),
                                            m.weight_status
                                        ))
                                        .size(11.0)
                                        .color(palette.muted),
                                    );
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if m.weight_status == WeightStatus::CachedVerified {
                                        if ui
                                            .add_enabled(
                                                !self.model_busy,
                                                egui::Button::new("Remove"),
                                            )
                                            .clicked()
                                        {
                                            self.model_busy = true;
                                            spawn_model_remove(
                                                self.worker.tx.clone(),
                                                ctx.clone(),
                                                m.id.clone(),
                                            );
                                        }
                                    } else if ui
                                        .add_enabled(
                                            !self.model_busy,
                                            egui::Button::new("Download"),
                                        )
                                        .clicked()
                                    {
                                        let cancel = CancelToken::new();
                                        self.model_cancel = Some(cancel.clone());
                                        self.model_busy = true;
                                        self.model_progress_pct = 0.0;
                                        spawn_model_download(
                                            self.worker.tx.clone(),
                                            ctx.clone(),
                                            m.id.clone(),
                                            false,
                                            cancel,
                                        );
                                    }
                                });
                            });
                        });
                        ui.add_space(4.0);
                    }
                } else {
                    ui.label("Loading model registry…");
                }
            });
        self.show_model_manager = open;
    }

    fn render_how_it_works_modal(&mut self, ctx: &egui::Context, palette: &Palette) {
        if !self.show_how_it_works {
            return;
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.show_how_it_works = false;
            return;
        }
        let mut open = self.show_how_it_works;
        egui::Window::new("How VideoEncode Works")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size([560.0, 520.0])
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Choose the right mode and share hidden files safely")
                        .size(12.0)
                        .color(palette.muted),
                );
                ui.separator();

                ScrollArea::vertical()
                    .id_salt("how_it_works_scroll")
                    .max_height(430.0)
                    .show(ui, |ui| {
                        card_frame(palette).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("1. Compare the Encoding Families")
                                    .size(13.0)
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            egui::Grid::new("families_grid")
                                .num_columns(4)
                                .spacing([12.0, 6.0])
                                .show(ui, |ui| {
                                    for h in [
                                        "Mode",
                                        "Rate (1080p30)",
                                        "Survives Re-encode?",
                                        "Looks Normal?",
                                    ] {
                                        ui.label(
                                            RichText::new(h)
                                                .size(11.0)
                                                .strong()
                                                .color(palette.muted),
                                        );
                                    }
                                    ui.end_row();
                                    for row in [
                                        ("Raw Lossless", "1–16 GB/s", "No (exact copy)", "No (noise)"),
                                        ("YouTube Synthetic", "16–420 KB/s", "Yes (even 360p)", "No (B/W grid)"),
                                        ("Stego SEI (Bitstream)", "1–10+ MB/s", "No (remux only)", "Yes (identical!)"),
                                        ("Stego Audio (FFT)", "~80 B/s", "Yes (AAC/audio)", "Yes (video untouched!)"),
                                        ("Stego DSSS (Spread-Spec)", "~1.0 KB/s", "High (CRF ≤ 28)", "Near-invisible (±2)"),
                                        ("Stego Temporal (GOP-4)", "~3.4 KB/s", "Medium (CRF ≤ 24)", "Very clean stills"),
                                        ("Stego JND (Adaptive)", "~8.9 KB/s", "Med–High (CRF ≤ 25)", "Flat/dark untouched!"),
                                        ("Stego Chroma (Cb/Cr)", "~13.6 KB/s", "Medium (CRF ≤ 24)", "Luma untouched (∞ dB)"),
                                        ("Stego QIM (Perceptual)", "33–291 KB/s", "Yes (CRF 20–28)", "Subtle–moderate"),
                                    ] {
                                        ui.label(RichText::new(row.0).size(11.5).strong());
                                        ui.label(RichText::new(row.1).size(11.5).monospace());
                                        ui.label(RichText::new(row.2).size(11.5));
                                        ui.label(RichText::new(row.3).size(11.5));
                                        ui.end_row();
                                    }
                                });
                        });

                        ui.add_space(8.0);
                        card_frame(palette).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("2. Steganography Methods — Which should I pick?")
                                    .size(13.0)
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            for (lead, body) in [
                                (
                                    "Stego SEI (Zero Re-encode):",
                                    "Embeds encrypted data chunks inside standard H.264/HEVC metadata packets (SEI NALUs). Zero transcoding means instant speed, huge capacity, and 100% unchanged pixels. Best for AirDrop, USB, Drive, or direct downloads. Re-uploading to YouTube/WhatsApp strips it.",
                                ),
                                (
                                    "Stego DSSS (Spatial + Temporal Spread-Spectrum):",
                                    "Spreads each bit across 192 balanced 2×2 chips in 3 shuffled 16×16 luma blocks held over 4 frames using Improved Spread Spectrum (±2 luma max). Near-invisible even on solid dark backgrounds and highly resilient to compression (~1.0 KB/s).",
                                ),
                                (
                                    "Stego JND (Content-Adaptive Texture Masking):",
                                    "Scores neighbor brightness contrast per 16×16 block and skips flat/dark areas completely (0 pixel change!). Only textured regions (fur, edges, detail) carry smooth sine QIM bits (~8.9 KB/s).",
                                ),
                                (
                                    "Stego Chroma (Cb/Cr Chrominance):",
                                    "Leaves the luma (Y) brightness plane 100% untouched and modulates only the U/V color channels with smooth 16×16 sine QIM, exploiting the eye's lower sensitivity to subtle color shifts (~13.6 KB/s).",
                                ),
                                (
                                    "Stego Temporal (Inter-Frame GOP-4):",
                                    "Encodes bits in subtle temporal differences across 4-frame groups ([f0+f1] − [f2+f3]) with a normalized 2D sine window, removing spatial blockiness from still frames and screenshots (~3.4 KB/s).",
                                ),
                                (
                                    "Stego Audio (FFT Frequency Pairs):",
                                    "Copies the video stream untouched (-c:v copy) and hides shortened RS(128,96) packets in audio FFT frequency-pair magnitudes (1.5–10.5 kHz) with a 16-bit sync word (~80 B/s). Requires a non-silent audio track.",
                                ),
                                (
                                    "Stego Stealth (Smooth QIM 16×16, 2b/blk):",
                                    "Uses a zero-seam 2D sine window (Δ=12, RS 159) with circular-mean multi-frame combining across the whole frame (~32.7 KB/s).",
                                ),
                                (
                                    "Stego High / Balanced / Robust (Walsh-Hadamard QIM):",
                                    "Higher-capacity uniform luma QIM modes (34–291 KB/s) for denser files when slight texture noise on flat backgrounds is acceptable (survive CRF 22–28).",
                                ),
                            ] {
                                ui.label(RichText::new(lead).size(11.5).strong());
                                ui.label(RichText::new(body).size(11.5).color(palette.muted));
                                ui.add_space(3.0);
                            }
                            ui.label(
                                RichText::new(
                                    "Tip: All stego modes automatically try zlib/lzma compression first, often multiplying effective capacity 2×–10× for text and documents.",
                                )
                                .size(11.0)
                                .color(palette.subtle_text),
                            );
                        });

                        ui.add_space(8.0);
                        card_frame(palette).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("3. How the Recipient Safely Decodes Hidden Data")
                                    .size(13.0)
                                    .strong(),
                            );
                            ui.add_space(4.0);
                            for (lead, body) in [
                                (
                                    "Step 1 — Share the key separately:",
                                    "Send the video over any normal channel and send the passphrase (or generated 256-bit keyfile) over a separate secure app (e.g. Signal or in person).",
                                ),
                                (
                                    "Step 2 — AES-256-GCM authentication:",
                                    "With a passphrase or keyfile, both the payload AND its filename/SHA-256 are encrypted. In QIM modes, the key also scrambles where bits live in each frame. A wrong key or tampered video fails immediately before anything is saved.",
                                ),
                                (
                                    "Step 3 — Inspect before extracting:",
                                    "Switch to Inspect mode, enter the key, and drop the video. VideoEncode shows the hidden filename, size, compression, and SHA-256 without writing any file to disk.",
                                ),
                                (
                                    "Step 4 — Safe atomic writes:",
                                    "When decoding, directory traversal names like '../evil' are stripped automatically, and the output file is only committed after Reed-Solomon, AES-GCM, and SHA-256 all pass.",
                                ),
                            ] {
                                ui.label(RichText::new(lead).size(11.5).strong());
                                ui.label(RichText::new(body).size(11.5).color(palette.muted));
                                ui.add_space(3.0);
                            }
                        });
                    });

                ui.separator();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Done").clicked() {
                        self.show_how_it_works = false;
                    }
                });
            });
        if !open {
            self.show_how_it_works = false;
        }
    }
}

impl eframe::App for VideoEncodeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker();
        if self.pending_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !self.smoke_test && !self.update_auto_checked {
            self.update_auto_checked = true;
            self.checking_updates = true;
            self.update_manual_check = false;
            spawn_check_updates(self.worker.tx.clone(), ctx.clone());
        }
        self.handle_dropped_files(ctx);

        if self.is_working {
            if let Some(started) = self.operation_started {
                self.elapsed_seconds = started.elapsed().as_secs_f64();
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let active_theme = self.theme_selection.resolved();
        if self.last_applied_theme != Some(active_theme) {
            theme::apply_theme(ctx, active_theme);
            self.last_applied_theme = Some(active_theme);
        }
        let elapsed_secs = self.app_started.elapsed().as_secs_f64();
        theme::paint_seasonal_background(ctx, active_theme, elapsed_secs);

        if !self.smoke_test {
            ctx.request_repaint_after(Duration::from_millis(33));
        }

        let palette = Palette::from_theme(active_theme);

        self.render_bottom_status_bar(ctx, &palette);
        if self.show_log {
            self.render_log_panel(ctx, &palette);
        }
        self.render_sidebar(ctx, &palette, active_theme, elapsed_secs);

        egui::CentralPanel::default()
            .frame(Frame::NONE.inner_margin(Margin::same(18)))
            .show(ctx, |ui| {
                ScrollArea::vertical()
                    .id_salt("main_scroll")
                    .show(ui, |ui| {
                        self.render_header(ui, ctx, &palette, active_theme);
                        ui.add_space(12.0);

                        glass_card_frame(&palette, palette.primary).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if self.mode == AppMode::Encode && self.preset.is_stego() {
                                self.render_stego_payload_section(ui, ctx, &palette);
                            } else {
                                self.render_drop_zone(ui, ctx, &palette);
                            }
                        });

                        if self.mode == AppMode::Decode || self.mode == AppMode::Inspect {
                            ui.add_space(10.0);
                            glass_card_frame(&palette, palette.glow).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                self.render_youtube_url_section(ui, ctx, &palette);
                                ui.add_space(6.0);
                                self.render_decryption_section(ui, &palette);
                            });
                        }

                        ui.add_space(10.0);
                        glass_card_frame(&palette, palette.accent).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            match self.mode {
                                AppMode::Encode => self.render_encode_controls(ui, ctx, &palette),
                                AppMode::Decode => self.render_decode_controls(ui, ctx, &palette),
                                AppMode::Inspect => self.render_inspect_controls(ui, ctx, &palette),
                            }
                        });

                        ui.add_space(10.0);
                        self.render_status_section(ui, ctx, &palette);
                        ui.add_space(8.0);
                    });
            });

        self.render_how_it_works_modal(ctx, &palette);
        self.render_model_manager_modal(ctx, &palette);

        if self.smoke_test {
            self.smoke_frames_rendered += 1;
            if self.smoke_frames_rendered >= 1 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use videoencode_core::ToolStatus;

    fn mock_tools(ffmpeg_ok: bool, ffprobe_ok: bool, yt_ok: bool) -> ToolsReport {
        ToolsReport {
            ffmpeg: ToolStatus {
                name: "ffmpeg".into(),
                available: ffmpeg_ok,
                path: ffmpeg_ok.then(|| PathBuf::from("/usr/bin/ffmpeg")),
                version: None,
                install_hint: "Install FFmpeg".into(),
            },
            ffprobe: ToolStatus {
                name: "ffprobe".into(),
                available: ffprobe_ok,
                path: ffprobe_ok.then(|| PathBuf::from("/usr/bin/ffprobe")),
                version: None,
                install_hint: "Install FFprobe".into(),
            },
            yt_dlp: ToolStatus {
                name: "yt-dlp".into(),
                available: yt_ok,
                path: yt_ok.then(|| PathBuf::from("/usr/bin/yt-dlp")),
                version: None,
                install_hint: "Install yt-dlp".into(),
            },
            hw_encoder: None,
        }
    }

    #[test]
    fn missing_tool_error_transitions_state_cleanly_without_panicking() {
        let mut app = VideoEncodeApp::with_tools(mock_tools(false, true, false), false);
        assert!(!app.tools_report.all_required_available());
        let cancel = app.begin_operation("Encoding test…");
        assert!(app.is_working);
        assert!(app.active_cancel.is_some());
        drop(cancel);

        app.handle_worker_message(WorkerMessage::EncodeDone(Err(CoreError::MissingTool {
            tool: "ffmpeg".into(),
            install_hint: "Install FFmpeg via winget or apt.".into(),
        })));

        assert!(!app.is_working);
        assert!(app.active_cancel.is_none());
        assert_eq!(app.status_message, "Missing external tool");
        let err = app.error_message.as_deref().expect("error banner set");
        assert!(err.contains("ffmpeg"), "err={err}");
        assert!(err.contains("Install FFmpeg"), "err={err}");
        assert!(app
            .logs
            .iter()
            .any(|l| l.level == LogLevel::Error && l.message.contains("ffmpeg")));
    }

    #[test]
    fn unset_decode_output_resolves_to_selected_file_parent_then_downloads() {
        let dl = Path::new("/home/user/Downloads");

        // Local file with explicit parent -> uses parent directory
        let out_local = resolve_decode_output_path(
            None,
            Some(Path::new("/tmp/videos/secret.mp4")),
            false,
            Some(dl),
        );
        assert_eq!(out_local, Some(PathBuf::from("/tmp/videos")));

        // Bare filename without parent -> falls back to Downloads
        let out_bare =
            resolve_decode_output_path(None, Some(Path::new("secret.mp4")), false, Some(dl));
        assert_eq!(out_bare, Some(dl.to_path_buf()));

        // URL source with unset output -> falls back to Downloads
        let out_url = resolve_decode_output_path(None, None, true, Some(dl));
        assert_eq!(out_url, Some(dl.to_path_buf()));

        // Explicit user-chosen output wins over both
        let explicit = Path::new("/custom/out");
        let out_explicit = resolve_decode_output_path(
            Some(explicit),
            Some(Path::new("/tmp/videos/secret.mp4")),
            false,
            Some(dl),
        );
        assert_eq!(out_explicit, Some(explicit.to_path_buf()));
    }

    #[test]
    fn all_presets_present_and_valid_in_core() {
        assert_eq!(PresetOption::ALL.len(), 24);
        for p in PresetOption::ALL {
            assert!(
                preset_config(p.id()).is_ok(),
                "preset {} missing in core",
                p.id()
            );
        }
    }

    #[test]
    fn activity_log_caps_at_500_entries() {
        let mut app = VideoEncodeApp::with_tools(mock_tools(true, true, true), false);
        app.logs.clear();
        for i in 0..550 {
            app.append_log(format!("entry-{i}"), LogLevel::Info);
        }
        assert_eq!(app.logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(
            app.logs.first().map(|l| l.message.as_str()),
            Some("entry-50")
        );
        assert_eq!(
            app.logs.last().map(|l| l.message.as_str()),
            Some("entry-549")
        );
    }

    #[test]
    fn formatters_and_url_validation_work() {
        assert_eq!(Formatters::bytes(512), "512 B");
        assert_eq!(Formatters::bytes(1536), "1.50 KiB");
        assert_eq!(Formatters::comma_u64(1_234_567), "1,234,567");
        assert_eq!(Formatters::bps(31.9e9), "31.900 Gbps");
        assert_eq!(Formatters::rate_bytes_per_sec(99_700.0), "99.7 KB/s");
        assert_eq!(Formatters::clock(65.0), "01:05");
        assert_eq!(Formatters::clock(3661.0), "1:01:01");
        assert!(is_valid_url("https://youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_valid_url("not-a-url"));
    }
}
