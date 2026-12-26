use std::f32::consts::{PI, TAU};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Color32, CornerRadius, Frame, LayerId, Margin, Mesh, Pos2, RichText, Shadow, Shape,
    Stroke, Ui, Vec2,
};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SeasonalTheme {
    Spring,
    Summer,
    Autumn,
    Winter,
    Halloween,
    Christmas,
    Easter,
}

impl SeasonalTheme {
    pub const SEASONS: [Self; 4] = [Self::Spring, Self::Summer, Self::Autumn, Self::Winter];
    pub const HOLIDAYS: [Self; 3] = [Self::Halloween, Self::Christmas, Self::Easter];

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Spring => "Spring",
            Self::Summer => "Summer",
            Self::Autumn => "Autumn",
            Self::Winter => "Winter",
            Self::Halloween => "Halloween",
            Self::Christmas => "Christmas",
            Self::Easter => "Easter",
        }
    }

    pub fn edition_title(self) -> &'static str {
        match self {
            Self::Spring => "Spring Edition",
            Self::Summer => "Summer Edition",
            Self::Autumn => "Autumn Edition",
            Self::Winter => "Winter Edition",
            Self::Halloween => "Halloween Edition",
            Self::Christmas => "Christmas Edition",
            Self::Easter => "Easter Edition",
        }
    }

    pub fn primary(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(245, 143, 184),
            Self::Summer => Color32::from_rgb(46, 212, 191),
            Self::Autumn => Color32::from_rgb(247, 122, 36),
            Self::Winter => Color32::from_rgb(97, 184, 252),
            Self::Halloween => Color32::from_rgb(255, 117, 26),
            Self::Christmas => Color32::from_rgb(33, 173, 115),
            Self::Easter => Color32::from_rgb(194, 143, 250),
        }
    }

    pub fn secondary(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(77, 217, 133),
            Self::Summer => Color32::from_rgb(250, 115, 133),
            Self::Autumn => Color32::from_rgb(219, 56, 56),
            Self::Winter => Color32::from_rgb(51, 214, 230),
            Self::Halloween => Color32::from_rgb(168, 84, 247),
            Self::Christmas => Color32::from_rgb(230, 61, 79),
            Self::Easter => Color32::from_rgb(94, 232, 204),
        }
    }

    pub fn accent(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(250, 219, 87),
            Self::Summer => Color32::from_rgb(252, 191, 46),
            Self::Autumn => Color32::from_rgb(245, 173, 41),
            Self::Winter => Color32::from_rgb(194, 224, 255),
            Self::Halloween => Color32::from_rgb(148, 224, 51),
            Self::Christmas => Color32::from_rgb(245, 199, 82),
            Self::Easter => Color32::from_rgb(252, 224, 117),
        }
    }

    pub fn glow(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(125, 212, 252),
            Self::Summer => Color32::from_rgb(56, 189, 247),
            Self::Autumn => Color32::from_rgb(252, 204, 92),
            Self::Winter => Color32::from_rgb(140, 222, 255),
            Self::Halloween => Color32::from_rgb(191, 133, 252),
            Self::Christmas => Color32::from_rgb(140, 222, 255),
            Self::Easter => Color32::from_rgb(250, 168, 212),
        }
    }

    pub fn bg_top(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(13, 23, 20),
            Self::Summer => Color32::from_rgb(8, 20, 33),
            Self::Autumn => Color32::from_rgb(23, 15, 10),
            Self::Winter => Color32::from_rgb(8, 15, 28),
            Self::Halloween => Color32::from_rgb(15, 8, 23),
            Self::Christmas => Color32::from_rgb(10, 23, 20),
            Self::Easter => Color32::from_rgb(18, 13, 28),
        }
    }

    pub fn bg_bottom(self) -> Color32 {
        match self {
            Self::Spring => Color32::from_rgb(26, 15, 23),
            Self::Summer => Color32::from_rgb(26, 15, 28),
            Self::Autumn => Color32::from_rgb(28, 13, 13),
            Self::Winter => Color32::from_rgb(15, 23, 36),
            Self::Halloween => Color32::from_rgb(26, 10, 13),
            Self::Christmas => Color32::from_rgb(23, 13, 20),
            Self::Easter => Color32::from_rgb(13, 23, 23),
        }
    }

    pub fn strip_colors(self) -> [Color32; 7] {
        let p = self.primary();
        let s = self.secondary();
        let a = self.accent();
        let g = self.glow();
        match self {
            Self::Summer => [a, s, p, g, a, s, p],
            Self::Winter => [g, p, s, a, g, p, s],
            Self::Christmas => [s, a, p, g, s, a, p],
            Self::Spring | Self::Autumn | Self::Halloween | Self::Easter => [p, s, a, g, p, s, a],
        }
    }

    pub fn for_today() -> Self {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let days = secs.div_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        Self::for_ymd(year, month, day)
    }

    pub fn for_ymd(year: i32, month: u32, day: u32) -> Self {
        // Holiday precedence
        if (month == 12 && day >= 1) || (month == 1 && day <= 6) {
            return Self::Christmas;
        }
        if (month == 10 && day >= 15) || (month == 11 && day <= 2) {
            return Self::Halloween;
        }
        let target_days = days_from_civil(year, month, day);
        let easter_days = western_easter_days(year);
        if target_days >= easter_days - 10 && target_days <= easter_days + 3 {
            return Self::Easter;
        }

        // Astronomical/meteorological seasons
        let mmdd = month * 100 + day;
        if (320..=620).contains(&mmdd) {
            Self::Spring
        } else if (621..=921).contains(&mmdd) {
            Self::Summer
        } else if (922..=1220).contains(&mmdd) {
            Self::Autumn
        } else {
            Self::Winter
        }
    }
}

/// Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

/// Howard Hinnant's days_from_civil algorithm (days since 1970-01-01).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = year as i64 - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Anonymous Gregorian algorithm for Western Easter Sunday, returned as days since 1970-01-01.
fn western_easter_days(year: i32) -> i64 {
    let a = year % 19;
    let b = year / 100;
    let c = year % 100;
    let d = b / 4;
    let e = b % 4;
    let f = (b + 8) / 25;
    let g = (b - f + 1) / 3;
    let h = (19 * a + b - d - g + 15) % 30;
    let i = c / 4;
    let k = c % 4;
    let l = (32 + 2 * e + 2 * i - h - k) % 7;
    let m = (a + 11 * h + 22 * l) / 451;
    let month = ((h + l - 7 * m + 114) / 31) as u32;
    let day = (((h + l - 7 * m + 114) % 31) + 1) as u32;
    days_from_civil(year, month, day)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ThemeSelection {
    Auto,
    Spring,
    Summer,
    Autumn,
    Winter,
    Halloween,
    Christmas,
    Easter,
}

impl ThemeSelection {
    pub fn id(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Spring => "spring",
            Self::Summer => "summer",
            Self::Autumn => "autumn",
            Self::Winter => "winter",
            Self::Halloween => "halloween",
            Self::Christmas => "christmas",
            Self::Easter => "easter",
        }
    }

    pub fn from_id(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "spring" => Self::Spring,
            "summer" => Self::Summer,
            "autumn" => Self::Autumn,
            "winter" => Self::Winter,
            "halloween" => Self::Halloween,
            "christmas" => Self::Christmas,
            "easter" => Self::Easter,
            _ => Self::Auto,
        }
    }

    pub fn from_theme(theme: SeasonalTheme) -> Self {
        match theme {
            SeasonalTheme::Spring => Self::Spring,
            SeasonalTheme::Summer => Self::Summer,
            SeasonalTheme::Autumn => Self::Autumn,
            SeasonalTheme::Winter => Self::Winter,
            SeasonalTheme::Halloween => Self::Halloween,
            SeasonalTheme::Christmas => Self::Christmas,
            SeasonalTheme::Easter => Self::Easter,
        }
    }

    pub fn resolved(self) -> SeasonalTheme {
        match self {
            Self::Auto => SeasonalTheme::for_today(),
            Self::Spring => SeasonalTheme::Spring,
            Self::Summer => SeasonalTheme::Summer,
            Self::Autumn => SeasonalTheme::Autumn,
            Self::Winter => SeasonalTheme::Winter,
            Self::Halloween => SeasonalTheme::Halloween,
            Self::Christmas => SeasonalTheme::Christmas,
            Self::Easter => SeasonalTheme::Easter,
        }
    }
}

fn theme_config_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dir).join("videoencode").join("theme.txt"));
    }
    #[cfg(windows)]
    if let Some(dir) = std::env::var_os("APPDATA").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(dir).join("videoencode").join("theme.txt"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("videoencode")
                .join("theme.txt"),
        );
    }
    None
}

pub fn load_saved_theme_selection() -> ThemeSelection {
    let Some(path) = theme_config_path() else {
        return ThemeSelection::Auto;
    };
    match std::fs::read_to_string(path) {
        Ok(contents) => ThemeSelection::from_id(&contents),
        Err(_) => ThemeSelection::Auto,
    }
}

pub fn save_theme_selection(selection: ThemeSelection) {
    let Some(path) = theme_config_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, selection.id());
}

pub struct Palette {
    pub primary: Color32,
    pub accent: Color32,
    pub glow: Color32,
    pub bg_top: Color32,
    pub green: Color32,
    pub orange: Color32,
    pub red: Color32,
    pub muted: Color32,
    pub subtle_text: Color32,
    pub card_bg: Color32,
    pub card_border: Color32,
    pub sidebar_bg: Color32,
    pub input_bg: Color32,
    pub pill_bg: Color32,
    pub log_bg: Color32,
    pub warn_bg: Color32,
    pub err_bg: Color32,
}

impl Palette {
    pub fn from_theme(theme: SeasonalTheme) -> Self {
        let top = theme.bg_top();
        Self {
            primary: theme.primary(),
            accent: theme.accent(),
            glow: theme.glow(),
            bg_top: top,
            green: Color32::from_rgb(52, 211, 153),
            orange: Color32::from_rgb(251, 191, 36),
            red: Color32::from_rgb(248, 113, 113),
            muted: Color32::from_rgb(168, 180, 196),
            subtle_text: Color32::from_rgb(122, 134, 152),
            card_bg: Color32::from_rgba_unmultiplied(
                top.r().saturating_add(18),
                top.g().saturating_add(18),
                top.b().saturating_add(22),
                172,
            ),
            card_border: Color32::from_rgba_unmultiplied(255, 255, 255, 48),
            sidebar_bg: Color32::from_rgba_unmultiplied(
                top.r().saturating_add(8),
                top.g().saturating_add(8),
                top.b().saturating_add(12),
                202,
            ),
            input_bg: Color32::from_rgba_unmultiplied(0, 0, 0, 88),
            pill_bg: Color32::from_rgba_unmultiplied(255, 255, 255, 26),
            log_bg: Color32::from_rgba_unmultiplied(0, 0, 0, 96),
            warn_bg: Color32::from_rgba_unmultiplied(245, 158, 11, 34),
            err_bg: Color32::from_rgba_unmultiplied(239, 68, 68, 34),
        }
    }
}

pub fn with_alpha(c: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), alpha)
}

pub fn apply_theme(ctx: &egui::Context, theme: SeasonalTheme) {
    let mut style = (*ctx.style()).clone();
    let mut visuals = egui::Visuals::dark();
    let palette = Palette::from_theme(theme);

    visuals.panel_fill = Color32::TRANSPARENT;
    visuals.window_fill = Color32::from_rgba_unmultiplied(
        palette.bg_top.r().saturating_add(12),
        palette.bg_top.g().saturating_add(12),
        palette.bg_top.b().saturating_add(16),
        240,
    );
    visuals.window_stroke = Stroke::new(1.0_f32, with_alpha(palette.glow, 80));
    visuals.window_corner_radius = CornerRadius::same(14);
    visuals.extreme_bg_color = palette.input_bg;
    visuals.faint_bg_color = with_alpha(Color32::WHITE, 14);
    visuals.hyperlink_color = palette.glow;
    visuals.selection.bg_fill = with_alpha(palette.primary, 95);
    visuals.selection.stroke = Stroke::new(1.0_f32, palette.primary);

    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    visuals.widgets.inactive.bg_fill = with_alpha(Color32::WHITE, 20);
    visuals.widgets.inactive.weak_bg_fill = with_alpha(Color32::WHITE, 16);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, with_alpha(Color32::WHITE, 36));
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    visuals.widgets.hovered.bg_fill = with_alpha(palette.primary, 48);
    visuals.widgets.hovered.weak_bg_fill = with_alpha(palette.primary, 40);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, with_alpha(palette.primary, 130));
    visuals.widgets.active.corner_radius = CornerRadius::same(8);
    visuals.widgets.active.bg_fill = with_alpha(palette.primary, 82);
    visuals.widgets.active.weak_bg_fill = with_alpha(palette.primary, 70);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette.primary);

    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    ctx.set_style(style);
}

fn draw_bokeh_orb(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    color: Color32,
    peak_alpha: f32,
) {
    const LAYERS: usize = 8;
    for i in (0..LAYERS).rev() {
        let frac = (i + 1) as f32 / LAYERS as f32;
        let r = radius * frac;
        let a = (peak_alpha * (1.0 - frac * 0.85) / LAYERS as f32 * 255.0).clamp(0.0, 255.0) as u8;
        if a > 0 {
            painter.circle_filled(center, r, with_alpha(color, a));
        }
    }
}

fn rotated_polygon(center: Pos2, angle: f32, local_pts: &[(f32, f32)]) -> Vec<Pos2> {
    let (sin_a, cos_a) = angle.sin_cos();
    local_pts
        .iter()
        .map(|&(lx, ly)| {
            Pos2::new(
                center.x + lx * cos_a - ly * sin_a,
                center.y + lx * sin_a + ly * cos_a,
            )
        })
        .collect()
}

pub fn paint_seasonal_background(ctx: &egui::Context, theme: SeasonalTheme, elapsed_secs: f64) {
    let rect = ctx.screen_rect();
    if rect.width() <= 1.0 || rect.height() <= 1.0 {
        return;
    }
    let painter = ctx.layer_painter(LayerId::background());

    // 1. Diagonal gradient mesh from bg_top (top-left) to bg_bottom (bottom-right)
    let top = theme.bg_top();
    let bot = theme.bg_bottom();
    let mid = Color32::from_rgb(
        ((top.r() as u16 + bot.r() as u16) / 2) as u8,
        ((top.g() as u16 + bot.g() as u16) / 2) as u8,
        ((top.b() as u16 + bot.b() as u16) / 2) as u8,
    );
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), mid);
    mesh.colored_vertex(rect.left_bottom(), mid);
    mesh.colored_vertex(rect.right_bottom(), bot);
    mesh.add_triangle(0, 1, 3);
    mesh.add_triangle(0, 3, 2);
    painter.add(Shape::mesh(mesh));

    // 2. Three soft ambient bokeh orbs matching macOS / usbtest layout
    let w = rect.width();
    let h = rect.height();
    draw_bokeh_orb(
        &painter,
        Pos2::new(rect.left() + w * 0.18, rect.top() + h * 0.18),
        240.0,
        theme.primary(),
        0.58,
    );
    draw_bokeh_orb(
        &painter,
        Pos2::new(rect.left() + w * 0.85, rect.top() + h * 0.22),
        230.0,
        theme.secondary(),
        0.48,
    );
    draw_bokeh_orb(
        &painter,
        Pos2::new(rect.left() + w * 0.55, rect.top() + h * 0.88),
        210.0,
        theme.accent(),
        0.36,
    );

    // 3. 42 deterministic theme-specific ambient particles
    let height_span = (h + 28.0).max(120.0);
    let width_span = (w + 30.0).max(100.0);
    let t = elapsed_secs as f32;

    for i in 0..42usize {
        let seed = (i * 97 + 13) as f64;
        let x_ratio = ((seed * 0.618_033_988_7).fract()) as f32;
        let speed = (18 + (i % 7) * 5) as f32;
        let size = 2.0 + (i % 4) as f32 * 1.1;
        let drift = (8 + (i % 5) * 4) as f32;
        let phase = i as f32 * 0.7;
        let opacity = 0.22 + (i % 5) as f32 * 0.08;
        let spin = if i % 2 == 0 { 1.0 } else { -1.0 } * (0.6 + (i % 5) as f32 * 0.22);
        let variant = i % 6;

        let drift_offset = (t * 0.9 + phase).sin() * drift;
        let angle = t * spin + phase;

        match theme {
            SeasonalTheme::Spring => {
                // Swaying rotated cherry blossom petals
                let y = rect.top() + (t * speed + phase * 60.0).rem_euclid(height_span) - 14.0;
                let x = rect.left() + x_ratio * w + drift_offset * 1.35;
                let c = if variant == 0 {
                    Color32::WHITE
                } else {
                    theme.primary()
                };
                let alpha = ((opacity + 0.08) * 255.0).clamp(0.0, 255.0) as u8;
                let rx = size * 1.15;
                let ry = size * 0.68;
                let pts = rotated_polygon(
                    Pos2::new(x, y),
                    angle,
                    &[
                        (0.0, -ry),
                        (rx * 0.72, -ry * 0.55),
                        (rx, 0.0),
                        (rx * 0.72, ry * 0.55),
                        (0.0, ry),
                        (-rx * 0.72, ry * 0.55),
                        (-rx, 0.0),
                        (-rx * 0.72, -ry * 0.55),
                    ],
                );
                painter.add(Shape::convex_polygon(
                    pts,
                    with_alpha(c, alpha),
                    Stroke::NONE,
                ));
            }
            SeasonalTheme::Summer => {
                // Upward-drifting glowing fireflies / sun motes
                let raw_y = (t * (speed * 0.65) + phase * 70.0).rem_euclid(height_span);
                let y = rect.bottom() + 14.0 - raw_y;
                let x = rect.left() + x_ratio * w + drift_offset;
                let pulse = 0.35 + 0.65 * (0.5 + 0.5 * (t * 2.6 + phase * 2.0).sin());
                let c = if variant % 3 == 0 {
                    theme.primary()
                } else {
                    theme.accent()
                };
                let r = size * 0.9;
                let halo_a = (opacity * pulse * 0.35 * 255.0).clamp(0.0, 255.0) as u8;
                let core_a = (opacity * pulse * 1.5 * 255.0).clamp(0.0, 255.0) as u8;
                painter.circle_filled(Pos2::new(x, y), r * 2.2, with_alpha(c, halo_a));
                painter.circle_filled(Pos2::new(x, y), r * 0.7, with_alpha(c, core_a));
            }
            SeasonalTheme::Autumn => {
                // Tumbling rotated leaf diamonds drifting diagonally downward
                let y =
                    rect.top() + (t * (speed * 0.92) + phase * 64.0).rem_euclid(height_span) - 14.0;
                let base_x = (x_ratio * w + t * 10.0).rem_euclid(width_span) - 15.0;
                let x = rect.left() + base_x + drift_offset * 1.15;
                let c = match variant % 3 {
                    0 => theme.primary(),
                    1 => theme.secondary(),
                    _ => theme.accent(),
                };
                let s = size * 1.35;
                let alpha = ((opacity + 0.14) * 255.0).clamp(0.0, 255.0) as u8;
                let pts = rotated_polygon(
                    Pos2::new(x, y),
                    angle,
                    &[(0.0, -s), (s * 0.68, 0.0), (0.0, s), (-s * 0.68, 0.0)],
                );
                painter.add(Shape::convex_polygon(
                    pts,
                    with_alpha(c, alpha),
                    Stroke::NONE,
                ));
            }
            SeasonalTheme::Winter => {
                // Crisp falling snow dots + occasional 6-ray star crystal sparkles
                let y = rect.top() + (t * speed + phase * 60.0).rem_euclid(height_span) - 14.0;
                let x = rect.left() + x_ratio * w + drift_offset;
                let center = Pos2::new(x, y);
                if variant == 0 {
                    let r = size * 1.55;
                    let twinkle = 0.55 + 0.45 * (t * 2.2 + phase).sin();
                    let alpha = ((opacity + 0.22) * twinkle * 255.0).clamp(0.0, 255.0) as u8;
                    let stroke = Stroke::new(1.0_f32, with_alpha(theme.glow(), alpha));
                    for ray in 0..3 {
                        let a = angle * 0.35 + ray as f32 * PI / 3.0;
                        let dx = a.cos() * r;
                        let dy = a.sin() * r;
                        painter.line_segment(
                            [Pos2::new(x - dx, y - dy), Pos2::new(x + dx, y + dy)],
                            stroke,
                        );
                    }
                } else {
                    let c = if variant % 2 == 0 {
                        Color32::WHITE
                    } else {
                        theme.accent()
                    };
                    let alpha = (opacity * 255.0).clamp(0.0, 255.0) as u8;
                    painter.circle_filled(center, size * 0.55, with_alpha(c, alpha));
                }
            }
            SeasonalTheme::Halloween => {
                // Rising glowing embers + flapping bat-wing silhouettes
                let raw_y = (t * (speed * 0.78) + phase * 68.0).rem_euclid(height_span);
                let y = rect.bottom() + 14.0 - raw_y;
                let x = rect.left() + x_ratio * w + drift_offset * 1.1;
                if variant == 0 {
                    let wing_w = size * 2.4;
                    let wing_h = size * 0.9;
                    let flap = (t * 4.5 + phase).sin() * wing_h * 0.75;
                    let alpha = ((opacity + 0.18) * 255.0).clamp(0.0, 255.0) as u8;
                    let stroke = Stroke::new(1.4_f32, with_alpha(theme.secondary(), alpha));
                    let left = Pos2::new(x - wing_w, y + flap);
                    let mid = Pos2::new(x, y - wing_h * 0.2);
                    let right = Pos2::new(x + wing_w, y + flap);
                    painter.line_segment([left, mid], stroke);
                    painter.line_segment([mid, right], stroke);
                } else {
                    let c = match variant % 3 {
                        1 => theme.primary(),
                        2 => theme.secondary(),
                        _ => theme.accent(),
                    };
                    let flicker = 0.5 + 0.5 * (t * 3.4 + phase * 1.7).sin();
                    let r = size * 0.95;
                    let halo_a = (opacity * flicker * 0.35 * 255.0).clamp(0.0, 255.0) as u8;
                    let core_a = (opacity * 1.25 * 255.0).clamp(0.0, 255.0) as u8;
                    painter.circle_filled(Pos2::new(x, y), r * 2.0, with_alpha(c, halo_a));
                    painter.circle_filled(Pos2::new(x, y), r * 0.65, with_alpha(c, core_a));
                }
            }
            SeasonalTheme::Christmas => {
                // Gentle snowfall + occasional soft golden sparkles
                let y = rect.top() + (t * speed + phase * 60.0).rem_euclid(height_span) - 10.0;
                let x = rect.left() + x_ratio * w + drift_offset;
                if variant == 0 {
                    let pulse = 0.45 + 0.55 * (t * 2.8 + phase).sin();
                    let r = size * 1.1;
                    let halo_a = (opacity * pulse * 0.45 * 255.0).clamp(0.0, 255.0) as u8;
                    let core_a = ((opacity + 0.2) * pulse * 255.0).clamp(0.0, 255.0) as u8;
                    painter.circle_filled(
                        Pos2::new(x, y),
                        r * 1.7,
                        with_alpha(theme.accent(), halo_a),
                    );
                    painter.circle_filled(
                        Pos2::new(x, y),
                        r * 0.6,
                        with_alpha(theme.accent(), core_a),
                    );
                } else {
                    let alpha = (opacity * 255.0).clamp(0.0, 255.0) as u8;
                    painter.circle_filled(
                        Pos2::new(x, y),
                        size * 0.55,
                        with_alpha(Color32::WHITE, alpha),
                    );
                }
            }
            SeasonalTheme::Easter => {
                // Gently rising pastel egg/oval confetti
                let raw_y = (t * (speed * 0.58) + phase * 65.0).rem_euclid(height_span);
                let y = rect.bottom() + 14.0 - raw_y;
                let x = rect.left() + x_ratio * w + drift_offset;
                let colors = [
                    theme.primary(),
                    theme.secondary(),
                    theme.accent(),
                    theme.glow(),
                ];
                let c = colors[variant % colors.count_len()];
                let alpha = ((opacity + 0.08) * 255.0).clamp(0.0, 255.0) as u8;
                let rx = size * 0.72;
                let ry = size * 0.98;
                let mut local = [(0.0f32, 0.0f32); 8];
                for (k, slot) in local.iter_mut().enumerate() {
                    let a = k as f32 * TAU / 8.0;
                    *slot = (a.cos() * rx, a.sin() * ry);
                }
                let pts = rotated_polygon(Pos2::new(x, y), angle * 0.7, &local);
                painter.add(Shape::convex_polygon(
                    pts,
                    with_alpha(c, alpha),
                    Stroke::NONE,
                ));
            }
        }
    }
}

trait ArrayLen {
    fn count_len(&self) -> usize;
}

impl<T, const N: usize> ArrayLen for [T; N] {
    fn count_len(&self) -> usize {
        N
    }
}

pub fn glass_card_frame(palette: &Palette, glow: Color32) -> Frame {
    Frame::new()
        .fill(palette.card_bg)
        .stroke(Stroke::new(1.0_f32, with_alpha(glow, 68)))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(14))
        .shadow(Shadow {
            offset: [0, 6],
            blur: 16,
            spread: 0,
            color: Color32::from_rgba_unmultiplied(0, 0, 0, 82),
        })
}

pub fn card_frame(palette: &Palette) -> Frame {
    glass_card_frame(palette, Color32::WHITE)
}

pub fn sidebar_frame(palette: &Palette) -> Frame {
    Frame::new()
        .fill(palette.sidebar_bg)
        .stroke(Stroke::new(1.0_f32, with_alpha(Color32::WHITE, 26)))
        .inner_margin(Margin::same(10))
}

pub fn tinted_banner_frame(fill: Color32, border: Color32) -> Frame {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
}

pub fn paint_accent_strip(ui: &mut Ui, theme: SeasonalTheme, elapsed_secs: f64) {
    let colors = theme.strip_colors();
    let t = elapsed_secs as f32;
    let total_w = 7.0 * 6.0 + 6.0 * 9.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, 12.0), egui::Sense::hover());
    let painter = ui.painter();
    let y = rect.center().y;
    for (idx, color) in colors.iter().enumerate() {
        let pulse = 0.55 + 0.45 * (t * 2.2 + idx as f32 * 0.9).sin();
        let x = rect.left() + 3.0 + idx as f32 * 15.0;
        let center = Pos2::new(x, y);
        let halo_a = (pulse * 0.35 * 255.0).clamp(0.0, 255.0) as u8;
        let core_a = (pulse * 255.0).clamp(0.0, 255.0) as u8;
        painter.circle_filled(center, 6.5, with_alpha(*color, halo_a));
        painter.circle_filled(center, 3.0, with_alpha(*color, core_a));
    }
}

pub fn glass_badge(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(with_alpha(color, 38))
        .stroke(Stroke::new(1.0_f32, with_alpha(color, 130)))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(rect.center(), 4.5, with_alpha(color, 65));
                ui.painter().circle_filled(rect.center(), 3.0, color);
                ui.label(RichText::new(text).size(11.5).strong().color(color));
            });
        });
}

pub fn metric_tile(
    ui: &mut Ui,
    palette: &Palette,
    title: &str,
    value: &str,
    unit: &str,
    color: Color32,
) {
    Frame::new()
        .fill(with_alpha(color, 30))
        .stroke(Stroke::new(1.0_f32, with_alpha(color, 105)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(title).size(11.5).color(palette.muted));
            ui.label(RichText::new(value).size(20.0).strong().color(color));
            ui.label(RichText::new(unit).size(10.5).color(palette.subtle_text));
        });
}

pub fn pill_badge(ui: &mut Ui, text: &str, fill: Color32, text_color: Color32) {
    Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, with_alpha(text_color, 55)))
        .corner_radius(CornerRadius::same(255))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).strong().color(text_color));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_resolves_all_seasons_and_holidays() {
        // Christmas window (Dec 1 - Jan 6)
        assert_eq!(
            SeasonalTheme::for_ymd(2026, 12, 25),
            SeasonalTheme::Christmas
        );
        assert_eq!(
            SeasonalTheme::for_ymd(2026, 12, 1),
            SeasonalTheme::Christmas
        );
        assert_eq!(SeasonalTheme::for_ymd(2027, 1, 2), SeasonalTheme::Christmas);
        assert_eq!(SeasonalTheme::for_ymd(2027, 1, 6), SeasonalTheme::Christmas);

        // Halloween window (Oct 15 - Nov 2)
        assert_eq!(
            SeasonalTheme::for_ymd(2026, 10, 15),
            SeasonalTheme::Halloween
        );
        assert_eq!(
            SeasonalTheme::for_ymd(2026, 10, 31),
            SeasonalTheme::Halloween
        );
        assert_eq!(
            SeasonalTheme::for_ymd(2026, 11, 2),
            SeasonalTheme::Halloween
        );

        // Easter 2025 is 2025-04-20 (window: Apr 10 - Apr 23)
        assert_eq!(SeasonalTheme::for_ymd(2025, 4, 9), SeasonalTheme::Spring);
        assert_eq!(SeasonalTheme::for_ymd(2025, 4, 10), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2025, 4, 20), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2025, 4, 23), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2025, 4, 24), SeasonalTheme::Spring);

        // Easter 2026 is 2026-04-05 (window: Mar 26 - Apr 8)
        assert_eq!(SeasonalTheme::for_ymd(2026, 3, 25), SeasonalTheme::Spring);
        assert_eq!(SeasonalTheme::for_ymd(2026, 3, 26), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2026, 4, 5), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2026, 4, 8), SeasonalTheme::Easter);
        assert_eq!(SeasonalTheme::for_ymd(2026, 4, 9), SeasonalTheme::Spring);

        // Four seasons outside holiday windows
        assert_eq!(SeasonalTheme::for_ymd(2026, 5, 15), SeasonalTheme::Spring);
        assert_eq!(SeasonalTheme::for_ymd(2026, 7, 15), SeasonalTheme::Summer);
        assert_eq!(SeasonalTheme::for_ymd(2026, 9, 25), SeasonalTheme::Autumn);
        assert_eq!(SeasonalTheme::for_ymd(2026, 11, 20), SeasonalTheme::Autumn);
        assert_eq!(SeasonalTheme::for_ymd(2026, 2, 10), SeasonalTheme::Winter);
        assert_eq!(SeasonalTheme::for_ymd(2026, 1, 7), SeasonalTheme::Winter);
    }

    #[test]
    fn theme_selection_round_trips() {
        for sel in [
            ThemeSelection::Auto,
            ThemeSelection::Spring,
            ThemeSelection::Summer,
            ThemeSelection::Autumn,
            ThemeSelection::Winter,
            ThemeSelection::Halloween,
            ThemeSelection::Christmas,
            ThemeSelection::Easter,
        ] {
            assert_eq!(ThemeSelection::from_id(sel.id()), sel);
        }
        assert_eq!(ThemeSelection::from_id("unknown"), ThemeSelection::Auto);
    }
}
