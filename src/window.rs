//! The window: one row per app that makes sound.
use crate::board::{App as Row, Board, MAX, Want};
use crate::{keep, wasapi};
use eframe::egui::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

/// Colours for one theme.
#[derive(Clone, Copy)]
struct Pal {
    ground: Color32,
    card: Color32,
    line: Color32,
    text: Color32,
    soft: Color32,
    track: Color32,
    cool: Color32,
    hot: Color32,
    bad: Color32,
}

const DARK: Pal = Pal {
    ground: Color32::from_rgb(0x13, 0x16, 0x1b),
    card: Color32::from_rgb(0x1b, 0x1f, 0x26),
    line: Color32::from_rgb(0x2a, 0x30, 0x3a),
    text: Color32::from_rgb(0xee, 0xf0, 0xf3),
    soft: Color32::from_rgb(0x98, 0xa1, 0xae),
    track: Color32::from_rgb(0x2b, 0x31, 0x3b),
    cool: Color32::from_rgb(0x7c, 0xa9, 0xd6),
    hot: Color32::from_rgb(0xf5, 0x9a, 0x3c),
    bad: Color32::from_rgb(0xf0, 0x7b, 0x72),
};
const LIGHT: Pal = Pal {
    ground: Color32::from_rgb(0xf1, 0xf3, 0xf6),
    card: Color32::from_rgb(0xff, 0xff, 0xff),
    line: Color32::from_rgb(0xdd, 0xe2, 0xe9),
    text: Color32::from_rgb(0x16, 0x1b, 0x22),
    soft: Color32::from_rgb(0x5a, 0x65, 0x74),
    track: Color32::from_rgb(0xdf, 0xe4, 0xeb),
    cool: Color32::from_rgb(0x2f, 0x6f, 0xb0),
    hot: Color32::from_rgb(0xc8, 0x62, 0x05),
    bad: Color32::from_rgb(0xb8, 0x33, 0x2a),
};

pub struct Win {
    board: Arc<Board>,
    worker: Option<std::thread::JoinHandle<()>>,
    icons: HashMap<String, Option<TextureHandle>>,
    open: Option<String>,
    note: Option<(String, f64)>,
    peaks: HashMap<String, f32>,
}

/// Segoe UI is on every Windows 11 machine. Without it egui's own font is used.
pub fn fonts(ctx: &Context) {
    let dir = std::env::var("WINDIR").unwrap_or("C:\\Windows".into());
    let mut f = FontDefinitions::default();
    for (name, file) in [("ui", "segoeui.ttf"), ("bold", "seguisb.ttf")] {
        if let Ok(d) = std::fs::read(format!("{dir}\\Fonts\\{file}")) {
            f.font_data.insert(name.into(), Arc::new(FontData::from_owned(d)));
            if name == "ui" {
                f.families.entry(FontFamily::Proportional).or_default().insert(0, name.into());
            }
        }
        let mut list = f.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
        if f.font_data.contains_key(name) {
            list.insert(0, name.into());
        }
        f.families.insert(FontFamily::Name(name.into()), list);
    }
    ctx.set_fonts(f);
}

fn bold(s: f32) -> FontId {
    FontId::new(s, FontFamily::Name("bold".into()))
}
fn plain(s: f32) -> FontId {
    FontId::new(s, FontFamily::Proportional)
}

/// The slider's first half is 0 to 100%, its second half 100 to 400%.
fn to_x(p: f32) -> f32 {
    if p <= 100.0 { p / 200.0 } else { 0.5 + (p - 100.0) / (MAX - 100.0) / 2.0 }
}
fn from_x(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    if x <= 0.5 { x * 200.0 } else { 100.0 + (x - 0.5) * 2.0 * (MAX - 100.0) }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

impl Win {
    pub fn new(board: Arc<Board>, worker: Option<std::thread::JoinHandle<()>>) -> Win {
        Win { board, worker, icons: HashMap::new(), open: None, note: None, peaks: HashMap::new() }
    }

    fn icon(&mut self, ctx: &Context, path: &str) -> Option<TextureId> {
        self.icons
            .entry(path.into())
            .or_insert_with(|| {
                let (w, h, px) = wasapi::icon(path)?;
                let img = ColorImage::from_rgba_unmultiplied([w, h], &px);
                Some(ctx.load_texture(path, img, TextureOptions::LINEAR))
            })
            .as_ref()
            .map(|t| t.id())
    }

    fn row(&mut self, ui: &mut Ui, a: &Row, c: Pal) {
        let mut w = self.board.get(&a.key);
        let before = w;
        let opened = self.open.as_deref() == Some(&a.key);
        Frame::new().fill(c.card).corner_radius(10).inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let icon = self.icon(ui.ctx(), &a.path);
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::hover());
                if let Some(t) = icon {
                    ui.painter().image(t, r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                } else {
                    ui.painter().rect_filled(r, 6, c.track);
                }
                ui.add_space(4.0);
                let room = ui.available_width() - 118.0;
                ui.scope(|ui| {
                    ui.set_max_width(room.max(40.0));
                    ui.add(Label::new(RichText::new(&a.name).font(bold(14.0)).color(c.text)).truncate());
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let t = RichText::new(if opened { "Less" } else { "Tone" }).font(plain(12.0)).color(c.soft);
                    let b = ui.add(Button::new(t).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, c.line)).corner_radius(6));
                    if b.on_hover_text("Equaliser and loudness").clicked() {
                        self.open = if opened { None } else { Some(a.key.clone()) };
                    }
                    ui.add_space(6.0);
                    let hot = w.percent > 100.5;
                    ui.label(
                        RichText::new(format!("{:.0}%", w.percent)).font(bold(16.0)).color(if hot { c.hot } else { c.text }),
                    );
                });
            });
            ui.add_space(8.0);
            let pk = self.peaks.entry(a.key.clone()).or_insert(0.0);
            *pk = a.peak.max(*pk * 0.86);
            let p = *pk;
            slider(ui, &a.name, &mut w.percent, p, c);
            if let Some(e) = &a.error {
                ui.add_space(4.0);
                ui.label(RichText::new(format!("Could not boost it: {e}")).font(plain(12.0)).color(c.bad));
            } else if w.needs_engine() && !a.boosted && !a.playing {
                ui.add_space(4.0);
                ui.label(RichText::new("Starts when it plays").font(plain(12.0)).color(c.soft));
            }
            if opened {
                ui.add_space(10.0);
                let r = ui.max_rect();
                ui.painter().hline(r.x_range(), ui.cursor().top(), Stroke::new(1.0, c.line));
                ui.add_space(10.0);
                let mut lev = w.level > 0.01;
                ui.checkbox(&mut lev, RichText::new("Even out loud and quiet").font(plain(13.0)).color(c.text));
                if lev != (w.level > 0.01) {
                    w.level = if lev { 1.0 } else { 0.0 };
                }
                ui.checkbox(&mut w.quick, RichText::new("Shorter delay (may click)").font(plain(13.0)).color(c.text));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for (i, name) in ["Bass", "Low", "Mid", "High", "Air"].iter().enumerate() {
                        ui.vertical(|ui| {
                            ui.set_width(52.0);
                            ui.spacing_mut().slider_width = 84.0;
                            let s = Slider::new(&mut w.eq[i], -12.0..=12.0).vertical().show_value(false).step_by(0.5);
                            let r = ui.add(s);
                            if r.double_clicked() {
                                w.eq[i] = 0.0;
                            }
                            ui.label(RichText::new(*name).font(plain(12.0)).color(c.soft));
                            ui.label(RichText::new(format!("{:+.0} dB", w.eq[i])).font(plain(11.0)).color(c.soft));
                        });
                    }
                });
                ui.add_space(6.0);
                if w != Want::default() && ui.button(RichText::new("Reset this app").font(plain(12.0))).clicked() {
                    w = Want::default();
                }
            }
        });
        if w != before {
            self.board.set(&a.key, w);
        }
    }
}

/// Takes off every boost and repairs what is stuck.
pub fn fix(board: &Board) -> usize {
    board.calm();
    // On a thread of its own: the window's thread belongs to another kind of COM.
    let t = std::thread::spawn(|| {
        wasapi::init();
        keep::sweep(&wasapi::sessions())
    });
    t.join().unwrap_or(0)
}

/// The volume bar. Drag, click, scroll, arrow keys; double-click goes back to 100%.
fn slider(ui: &mut Ui, name: &str, v: &mut f32, peak: f32, c: Pal) {
    let (r, mut resp) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::click_and_drag());
    let bar = Rect::from_center_size(r.center(), vec2(r.width() - 16.0, 8.0));
    let old = *v;
    if resp.double_clicked() {
        *v = 100.0;
    } else if (resp.dragged() || resp.clicked())
        && let Some(p) = resp.interact_pointer_pos()
    {
        let mut p = from_x((p.x - bar.left()) / bar.width());
        // 100% is easy to hit.
        if (to_x(p) - 0.5).abs() * bar.width() < 5.0 {
            p = 100.0;
        }
        *v = p.round();
    }
    if resp.hovered() {
        let d = ui.input(|i| i.smooth_scroll_delta().y);
        if d != 0.0 && ui.input(|i| i.modifiers.ctrl) {
            *v = (*v + d * 0.2).clamp(0.0, MAX).round();
        }
    }
    if resp.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(resp.id, EventFilter { horizontal_arrows: true, ..Default::default() })
        });
        ui.input(|i| {
            let n = i.num_presses(Key::ArrowRight) as f32 - i.num_presses(Key::ArrowLeft) as f32;
            *v = (*v + n * 5.0).clamp(0.0, MAX);
        });
    }
    if *v != old {
        resp.mark_changed();
    }
    let val = *v as f64;
    resp.widget_info(|| WidgetInfo::slider(true, val, name));
    let p = ui.painter();
    let x = |t: f32| bar.left() + bar.width() * t;
    p.rect_filled(bar, 4, c.track);
    let end = to_x(*v);
    let part = |a: f32, b: f32| Rect::from_x_y_ranges(x(a)..=x(b.max(a)), bar.y_range());
    p.rect_filled(part(0.0, end.min(0.5)), 4, c.cool);
    if end > 0.5 {
        // Warmer and warmer past 100%.
        let n = 48;
        for i in 0..n {
            let (a, b) = (0.5 + (end - 0.5) * i as f32 / n as f32, 0.5 + (end - 0.5) * (i + 1) as f32 / n as f32);
            p.rect_filled(part(a - 0.001, b), 0, mix(c.cool, c.hot, ((a - 0.5) * 2.0 / 0.35).min(1.0)));
        }
    }
    // The sound itself, along the bottom of the bar.
    let m = (peak.clamp(0.0, 1.0)).powf(0.5) * end;
    let lit = Rect::from_x_y_ranges(x(0.0)..=x(m), bar.bottom() + 4.0..=bar.bottom() + 6.0);
    p.rect_filled(lit, 1, mix(c.soft, c.text, 0.4));
    p.vline(x(0.5), bar.top() - 3.0..=bar.bottom() + 3.0, Stroke::new(1.5, c.soft));
    let k = pos2(x(end), bar.center().y);
    let rad = if resp.dragged() || resp.hovered() { 9.0 } else { 8.0 };
    p.circle_filled(k, rad, if *v > 100.5 { c.hot } else { c.text });
    if resp.has_focus() {
        p.circle_stroke(k, rad + 3.0, Stroke::new(2.0, c.cool));
    }
}

impl eframe::App for Win {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        self.show(ui);
    }

    /// Closing the window leaves the boosts on, beside the clock. Without an icon there it ends the program.
    fn logic(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().close_requested()) && crate::tray::ready() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            crate::tray::hide();
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.board.stop.store(true, SeqCst);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        crate::tray::stop();
    }
}

impl Win {
    pub fn show(&mut self, ui: &mut Ui) {
        let c = if ui.visuals().dark_mode { DARK } else { LIGHT };
        let apps = self.board.apps.lock().unwrap().clone();
        let now = ui.input(|i| i.time);
        ui.painter().rect_filled(ui.max_rect(), 0, c.ground);
        Frame::new().inner_margin(Margin::symmetric(14, 12)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Louder").font(bold(20.0)).color(c.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let t = RichText::new("Fix my sound").font(plain(12.0)).color(c.soft);
                    let b = ui.add(Button::new(t).fill(Color32::TRANSPARENT).stroke(Stroke::new(1.0, c.line)).corner_radius(6));
                    if b.on_hover_text("Takes off every boost and repairs stuck volumes").clicked() {
                        let n = fix(&self.board);
                        let t = if n > 0 { format!("Repaired {n}. ") } else { String::new() };
                        self.note = Some((format!("{t}Every boost is off."), now));
                    }
                });
            });
            if let Some((t, at)) = &self.note {
                if now - at < 5.0 {
                    ui.label(RichText::new(t).font(plain(12.0)).color(c.soft));
                } else {
                    self.note = None;
                }
            }
            ui.add_space(6.0);
            let foot = 24.0;
            ScrollArea::vertical().max_height((ui.available_height() - foot).max(80.0)).auto_shrink([false, false]).show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    if apps.is_empty() {
                        ui.add_space(60.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("Nothing is making sound").font(bold(15.0)).color(c.text));
                            ui.label(RichText::new("Play something and it appears here.").font(plain(13.0)).color(c.soft));
                        });
                    }
                    let mut rest = false;
                    for a in &apps {
                        if !a.heard && !rest {
                            rest = true;
                            ui.add_space(4.0);
                            ui.label(RichText::new("Quiet").font(bold(12.0)).color(c.soft));
                        }
                        self.row(ui, a, c);
                    }
                },
            );
            ui.add_space(4.0);
            let any = apps.iter().any(|a| a.boosted);
            let t = if any { "A boosted app plays about 55 ms later." } else { "Nothing is boosted." };
            ui.label(RichText::new(t).font(plain(12.0)).color(c.soft));
        });
        // Fast enough for the meters, and hardly anything when the window is out of sight.
        let ms = if ui.input(|i| i.focused) { 66 } else { 250 };
        ui.ctx().request_repaint_after(Duration::from_millis(ms));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable;

    fn board() -> Arc<Board> {
        let b = Board::open(None);
        b.apps.lock().unwrap().push(Row {
            key: "film".into(),
            name: "Film".into(),
            path: String::new(),
            playing: true,
            heard: true,
            peak: 0.2,
            boosted: false,
            error: None,
        });
        b
    }
    fn open(b: &Arc<Board>) -> Harness<'static, Win> {
        let mut h = Harness::builder().with_size(vec2(440.0, 900.0)).with_step_dt(0.02).build_ui_state(
            |ui, w: &mut Win| {
                fonts(ui.ctx());
                w.show(ui)
            },
            Win::new(b.clone(), None),
        );
        h.run_steps(3);
        h
    }

    #[test]
    fn bar_positions_round_trip() {
        for p in [0.0, 1.0, 50.0, 99.0, 100.0, 101.0, 250.0, 400.0] {
            assert!((from_x(to_x(p)) - p).abs() < 0.01);
        }
        assert_eq!(to_x(100.0), 0.5);
        assert_eq!(from_x(-1.0), 0.0);
        assert_eq!(from_x(2.0), MAX);
    }

    #[test]
    fn dragging_boosts_and_double_click_goes_back() {
        let b = board();
        let mut h = open(&b);
        let bars: Vec<Rect> = h.get_all_by_role(accesskit::Role::Slider).map(|n| n.rect()).collect();
        let bar = bars[0];
        assert!(bar.width() > 300.0);
        let at = |t: f32| pos2(bar.left() + 8.0 + (bar.width() - 16.0) * t, bar.center().y);
        h.hover_at(at(0.5));
        h.run_steps(2);
        h.drag_at(at(0.5));
        h.run_steps(2);
        h.hover_at(at(0.75));
        h.run_steps(2);
        h.drop_at(at(0.75));
        h.run_steps(2);
        assert_eq!(b.get("film").percent, 250.0);
        h.run_steps(40);
        for _ in 0..2 {
            h.hover_at(at(0.6));
            h.drag_at(at(0.6));
            h.run_steps(1);
            h.drop_at(at(0.6));
            h.run_steps(1);
        }
        assert_eq!(b.get("film").percent, 100.0);
    }

    #[test]
    fn tone_panel_and_fix() {
        let b = board();
        b.set("film", Want { percent: 300.0, ..Default::default() });
        b.set("quiet", Want { percent: 30.0, ..Default::default() });
        let mut h = open(&b);
        h.get_by_label("Tone").click();
        h.run_steps(3);
        h.get_by_label("Even out loud and quiet").click();
        h.run_steps(3);
        assert_eq!(b.get("film").level, 1.0);
        b.calm();
        assert_eq!(b.get("film"), Want::default());
        assert_eq!(b.get("quiet").percent, 30.0);
    }
}
