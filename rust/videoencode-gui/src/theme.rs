use eframe::egui::{self, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Ui};

pub struct Palette {
    pub accent: Color32,
    pub green: Color32,
    pub orange: Color32,
    pub red: Color32,
    pub muted: Color32,
    pub subtle_text: Color32,
    pub card_bg: Color32,
    pub card_border: Color32,
    pub input_bg: Color32,
    pub pill_bg: Color32,
    pub log_bg: Color32,
    pub warn_bg: Color32,
    pub err_bg: Color32,
}

impl Palette {
    pub fn from_ctx(ctx: &egui::Context) -> Self {
        let dark = ctx.style().visuals.dark_mode;
        if dark {
            Self {
                accent: Color32::from_rgb(56, 189, 248),
                green: Color32::from_rgb(52, 211, 153),
                orange: Color32::from_rgb(251, 191, 36),
                red: Color32::from_rgb(248, 113, 113),
                muted: Color32::from_rgb(148, 163, 184),
                subtle_text: Color32::from_rgb(100, 116, 139),
                card_bg: Color32::from_rgba_unmultiplied(30, 41, 59, 175),
                card_border: Color32::from_rgba_unmultiplied(71, 85, 105, 120),
                input_bg: Color32::from_rgb(15, 23, 42),
                pill_bg: Color32::from_rgba_unmultiplied(51, 65, 85, 180),
                log_bg: Color32::from_rgba_unmultiplied(15, 23, 42, 210),
                warn_bg: Color32::from_rgba_unmultiplied(245, 158, 11, 32),
                err_bg: Color32::from_rgba_unmultiplied(239, 68, 68, 32),
            }
        } else {
            Self {
                accent: Color32::from_rgb(2, 132, 199),
                green: Color32::from_rgb(22, 163, 74),
                orange: Color32::from_rgb(217, 119, 6),
                red: Color32::from_rgb(220, 38, 38),
                muted: Color32::from_rgb(100, 116, 139),
                subtle_text: Color32::from_rgb(148, 163, 184),
                card_bg: Color32::from_rgb(241, 245, 249),
                card_border: Color32::from_rgb(203, 213, 225),
                input_bg: Color32::WHITE,
                pill_bg: Color32::from_rgb(226, 232, 240),
                log_bg: Color32::from_rgb(248, 250, 252),
                warn_bg: Color32::from_rgba_unmultiplied(245, 158, 11, 28),
                err_bg: Color32::from_rgba_unmultiplied(220, 38, 38, 24),
            }
        }
    }
}

pub fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(6);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(6);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(6);
    ctx.set_style(style);
}

pub fn card_frame(palette: &Palette) -> Frame {
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, palette.card_border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
}

pub fn tinted_banner_frame(fill: Color32, border: Color32) -> Frame {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 8))
}

pub fn pill_badge(ui: &mut Ui, text: &str, fill: Color32, text_color: Color32) {
    Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.5).strong().color(text_color));
        });
}

pub fn kv_row(ui: &mut Ui, palette: &Palette, key: &str, value: &str, monospaced: bool) {
    ui.label(RichText::new(key).size(12.0).strong().color(palette.muted));
    let mut rt = RichText::new(value).size(if monospaced { 11.5 } else { 12.0 });
    if monospaced {
        rt = rt.monospace();
    }
    ui.add(egui::Label::new(rt).wrap());
    ui.end_row();
}
