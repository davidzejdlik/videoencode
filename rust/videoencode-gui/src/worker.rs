use std::path::PathBuf;
use std::sync::{mpsc, Arc};
use std::thread;

use eframe::egui;
use videoencode_core::models::{
    download_model, list_models, remove_model, verify_models, ModelDownloadResult,
    ModelRemoveResult, ModelsListReport, ModelsVerifyReport,
};
use videoencode_core::updater::{
    check_for_updates, install_update_and_relaunch, UpdateInfo, UpdateInstallResult,
};
use videoencode_core::{
    decode, encode, inspect, probe_tools, CancelToken, CoreError, DecodeRequest, DecodeResult,
    EncodeRequest, EncodeResult, InspectResult, ProgressCb, ProgressEvent, ToolsReport,
};

#[derive(Debug)]
pub enum WorkerMessage {
    Progress(ProgressEvent),
    EncodeDone(std::result::Result<EncodeResult, CoreError>),
    DecodeDone(std::result::Result<DecodeResult, CoreError>),
    InspectDone(std::result::Result<InspectResult, CoreError>),
    ToolsProbed(ToolsReport),
    ModelsListed(ModelsListReport),
    ModelDownloadDone(std::result::Result<ModelDownloadResult, CoreError>),
    ModelRemoveDone(std::result::Result<ModelRemoveResult, CoreError>),
    ModelVerifyDone(std::result::Result<ModelsVerifyReport, CoreError>),
    UpdateCheckDone(std::result::Result<UpdateInfo, CoreError>),
    UpdateInstallDone(std::result::Result<UpdateInstallResult, CoreError>),
}

pub struct WorkerChannel {
    pub tx: mpsc::Sender<WorkerMessage>,
    pub rx: mpsc::Receiver<WorkerMessage>,
}

impl Default for WorkerChannel {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }
}

pub fn spawn_encode(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    req: EncodeRequest,
    cancel: CancelToken,
) {
    thread::spawn(move || {
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let cb: Arc<ProgressCb> = Arc::new(move |ev| {
            let _ = tx_prog.send(WorkerMessage::Progress(ev));
            ctx_prog.request_repaint();
        });
        let res = encode(req, Some(&cancel), Some(cb.as_ref()));
        let _ = tx.send(WorkerMessage::EncodeDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_decode(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    req: DecodeRequest,
    cancel: CancelToken,
) {
    thread::spawn(move || {
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let cb: Arc<ProgressCb> = Arc::new(move |ev| {
            let _ = tx_prog.send(WorkerMessage::Progress(ev));
            ctx_prog.request_repaint();
        });
        let res = decode(req, Some(&cancel), Some(cb.as_ref()));
        let _ = tx.send(WorkerMessage::DecodeDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_inspect(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    source: String,
    password: Option<String>,
    keyfile: Option<PathBuf>,
    cancel: CancelToken,
) {
    thread::spawn(move || {
        let res = inspect(
            &source,
            password.as_deref(),
            keyfile.as_deref(),
            Some(&cancel),
        );
        let _ = tx.send(WorkerMessage::InspectDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_probe_tools(tx: mpsc::Sender<WorkerMessage>, ctx: egui::Context) {
    thread::spawn(move || {
        let report = probe_tools();
        let _ = tx.send(WorkerMessage::ToolsProbed(report));
        ctx.request_repaint();
    });
}

pub fn spawn_model_list(tx: mpsc::Sender<WorkerMessage>, ctx: egui::Context) {
    thread::spawn(move || {
        let report = list_models(false);
        let _ = tx.send(WorkerMessage::ModelsListed(report));
        ctx.request_repaint();
    });
}

pub fn spawn_model_download(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    model_id: String,
    force: bool,
    cancel: CancelToken,
) {
    thread::spawn(move || {
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let cb: Arc<ProgressCb> = Arc::new(move |ev| {
            let _ = tx_prog.send(WorkerMessage::Progress(ev));
            ctx_prog.request_repaint();
        });
        let res = download_model(&model_id, force, Some(&cancel), Some(cb.as_ref()));
        let _ = tx.send(WorkerMessage::ModelDownloadDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_model_remove(tx: mpsc::Sender<WorkerMessage>, ctx: egui::Context, model_id: String) {
    thread::spawn(move || {
        let res = remove_model(&model_id);
        let _ = tx.send(WorkerMessage::ModelRemoveDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_model_verify(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    model_id: Option<String>,
) {
    thread::spawn(move || {
        let res = verify_models(model_id.as_deref());
        let _ = tx.send(WorkerMessage::ModelVerifyDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_check_updates(tx: mpsc::Sender<WorkerMessage>, ctx: egui::Context) {
    thread::spawn(move || {
        let res = check_for_updates();
        let _ = tx.send(WorkerMessage::UpdateCheckDone(res));
        ctx.request_repaint();
    });
}

pub fn spawn_install_update(
    tx: mpsc::Sender<WorkerMessage>,
    ctx: egui::Context,
    info: UpdateInfo,
    cancel: CancelToken,
) {
    thread::spawn(move || {
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        let cb: Arc<ProgressCb> = Arc::new(move |ev| {
            let _ = tx_prog.send(WorkerMessage::Progress(ev));
            ctx_prog.request_repaint();
        });
        let res = install_update_and_relaunch(&info, Some(&cancel), Some(cb.as_ref()));
        let _ = tx.send(WorkerMessage::UpdateInstallDone(res));
        ctx.request_repaint();
    });
}
