//! W22 G3: headless UI acceptance sweep over 72 combinations
//! (3 themes x 2 languages x 3 window sizes x 4 display scales) plus one Eye Comfort
//! (max intensity) pass on Aqua Splash (24 more combinations).
//!
//! For every combination the full `AppShell` is rendered headless (`egui_kittest`) and these
//! screens are captured: the main window (grid with long Vietnamese text, edit box, audio and
//! video panels), each top menu opened, every Preferences page, Hotkeys, Style Editor, Style
//! Manager, Export, Properties, MKV import, Choose Encoding and Crash Recovery. The native
//! Open / Save / Save As file pickers are OS dialogs (rfd) and cannot be rendered headless.
//!
//! Automatic checks on the painted shapes of each screen (`checks` below):
//! - `text-clipped`: a text row cut by its clip rect (horizontally, or vertically at the
//!   window / dialog edge or by a clip region lower than one text line).
//! - `text-overlap`: two text rows of the same layer drawn over each other.
//! - `outside-window`: an interactive widget, dialog, or menu popup that is not fully inside the
//!   visible window (or a widget not fully inside its dialog).
//! - `menu-unreachable`: menu items painted below / right of the window that cannot be scrolled to.
//! - `text-contrast`: text contrast below 4.5:1 (3:1 for large text), WCAG 2.2 1.4.3, computed
//!   from the painted text colour over the composited fills below it.
//! - `control-contrast`: control boundaries, state indicators and vector icons below 3:1
//!   (WCAG 2.2 1.4.11), from the theme visuals and from painted strokes inside widgets.
//! - `layer-order`: a popup / combo list drawn under a dialog, or a dialog that does not get the
//!   clicks at its own centre.
//!
//! Modes:
//! - default (CI): the sweep runs every combination, and fails only on a (check, screen) pair that
//!   main already passes (`MAIN_KNOWN` lists the pairs with findings on main 61af834). This
//!   keeps CI deterministic while G1/G2 fix the known findings.
//! - `HLOUIS_W22_SWEEP_STRICT=1`: fails on any finding (turn on once the fixes land).
//! - `HLOUIS_W22_SWEEP_OUT=<dir>`: also writes `FINDINGS.md`, `findings.tsv` and PNG evidence
//!   (first occurrence of each distinct finding + one reference set per theme).
//! - `HLOUIS_W22_SWEEP_FILTER=<substring>`: only run combinations whose name contains it.
//! - `HLOUIS_W22_SWEEP_PNG=1` (with `_OUT`): render the PNG evidence with wgpu (passes then run
//!   one at a time).
//!
//! Known findings are summarised on stderr (count per (check, screen)) and do not fail the
//! default run; any other finding fails with its full detail. Cost: 8 tests (theme x language) of about 65 s each in a debug build on a
//! 16-thread desktop (67 s wall in parallel; 113 s wall on 4 cores). The combined report is
//! written by the pass that finishes last in the same process, so use `cargo test` (or
//! `tools/w22-sweep/run-sweep.ps1`) for reports; under nextest each pass still checks and
//! prints its own findings.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use ass_core::ScriptFile;
use egui::epaint::{ClippedShape, Mesh, Shape};
use egui::{Color32, Key, LayerId, Order, Pos2, Rect, Vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use i18n_catalog::Locale;
use playback::Clock;
use theme::{BaseTheme, ThemeSpec};
use ui_dialogs::ActiveDialog;
use ui_preferences::PrefsPage;
use ui_shell::AppShell;

struct ZeroClock;
impl Clock for ZeroClock {
    fn now_ns(&self) -> u64 {
        0
    }
}

// ---------------------------------------------------------------------------------------------
// Matrix
// ---------------------------------------------------------------------------------------------

const THEMES: [(&str, ThemeSpec); 3] = [
    ("Light", ThemeSpec::Light),
    ("Dark", ThemeSpec::Dark),
    ("Aqua", ThemeSpec::AquaSplash),
];
const EYE_AQUA: (&str, ThemeSpec) = (
    "AquaEye100",
    ThemeSpec::EyeComfort {
        base: BaseTheme::AquaSplash,
        strength: 100,
    },
);
const LANGS: [(&str, Locale); 2] = [("EN", Locale::En), ("VI", Locale::Vi)];
/// Window sizes in logical points: the app's real minimum (840x520 lp, `main.rs`
/// `initial_viewport_metrics`), a working size, and a maximized 1440x900 lp class.
const SIZES: [(&str, [f32; 2]); 3] = [
    ("min", [840.0, 520.0]),
    ("work", [1280.0, 800.0]),
    ("max", [1440.0, 900.0]),
];
/// Extra below-minimum size: restored window geometry can produce 725x485 lp (owner's PC at
/// 200 %, W21 K1/K2, W22 baseline "work" size). Run at 200 % for every theme and language.
const BELOW_MIN: (&str, [f32; 2], f32) = ("below", [725.0, 485.0], 2.0);
const SCALES: [f32; 4] = [1.0, 1.25, 1.5, 2.0];

const TOP_MENUS: [&str; 9] = [
    "menu-file",
    "menu-edit",
    "menu-subtitle",
    "menu-timing",
    "menu-video",
    "menu-audio",
    "menu-automation",
    "menu-view",
    "menu-help",
];

/// (check, screen) pairs that already have findings on main 61af834 (see
/// `W22-GUI-QA/sweep/FINDINGS-main.md`). The default run fails on any finding outside this list.
/// Remove a pair once G1/G2 fix it; never add one without recording why in the findings file.
const MAIN_KNOWN: &[(&str, &str)] = &[
    ("control-contrast", "dialog:export"),
    ("control-contrast", "dialog:hotkeys"),
    ("control-contrast", "dialog:mkv-import"),
    ("control-contrast", "dialog:properties"),
    ("control-contrast", "dialog:style-editor"),
    ("control-contrast", "dialog:style-manager"),
    ("control-contrast", "main"),
    ("control-contrast", "menu:edit"),
    ("control-contrast", "menu:video"),
    ("control-contrast", "menu:view"),
    ("control-contrast", "prefs:Advanced"),
    ("control-contrast", "prefs:Audio"),
    ("control-contrast", "prefs:General"),
    ("control-contrast", "prefs:InterfaceColours"),
    ("control-contrast", "prefs:Spelling"),
    ("control-contrast", "prefs:Video"),
    ("control-contrast", "theme-visuals"),
    ("dialog-position", "prefs:resize-to-max"),
    ("layer-order", "dialog:choose-encoding"),
    ("layer-order", "dialog:hotkeys"),
    ("layer-order", "dialog:mkv-import"),
    ("layer-order", "dialog:properties"),
    ("layer-order", "dialog:style-editor"),
    ("layer-order", "dialog:style-manager"),
    ("layer-order", "menu:subtitle"),
    ("layer-order", "menu:video"),
    ("layer-order", "prefs:Advanced"),
    ("layer-order", "prefs:Audio"),
    ("layer-order", "prefs:General"),
    ("layer-order", "prefs:InterfaceColours"),
    ("layer-order", "prefs:Spelling"),
    ("layer-order", "prefs:Video"),
    ("menu-unreachable", "menu:video"),
    ("outside-window", "dialog:choose-encoding"),
    ("outside-window", "dialog:properties"),
    ("outside-window", "dialog:style-editor"),
    ("outside-window", "dialog:style-manager"),
    ("outside-window", "main"),
    ("outside-window", "menu:video"),
    ("outside-window", "prefs:Audio"),
    ("outside-window", "prefs:InterfaceColours"),
    ("text-clipped", "dialog:style-manager"),
    ("text-clipped", "main"),
    ("text-clipped", "menu:video"),
    ("text-contrast", "dialog:crash-recovery"),
    ("text-contrast", "dialog:export"),
    ("text-contrast", "dialog:hotkeys"),
    ("text-contrast", "dialog:mkv-import"),
    ("text-contrast", "dialog:properties"),
    ("text-contrast", "dialog:style-editor"),
    ("text-contrast", "dialog:style-manager"),
    ("text-contrast", "main"),
    ("text-contrast", "menu:audio"),
    ("text-contrast", "menu:edit"),
    ("text-contrast", "menu:file"),
    ("text-contrast", "menu:subtitle"),
    ("text-contrast", "menu:timing"),
    ("text-contrast", "menu:view"),
    ("text-contrast", "prefs:Advanced"),
    ("text-contrast", "prefs:Audio"),
    ("text-contrast", "prefs:General"),
    ("text-contrast", "prefs:InterfaceColours"),
    ("text-contrast", "prefs:Spelling"),
    ("text-contrast", "prefs:Video"),
    ("text-contrast", "theme-palette"),
    ("theme-identity", "theme-palette"),
    ("untranslated", "dialog:export"),
    ("untranslated", "dialog:properties"),
];

// ---------------------------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Check {
    TextClipped,
    TextOverlap,
    OutsideWindow,
    MenuUnreachable,
    TextContrast,
    ControlContrast,
    LayerOrder,
    /// Selected / state colours that do not stand out, or a theme that only recolours accents.
    ThemeIdentity,
    /// A dialog that stays off-centre after the main window is resized (D15).
    DialogPosition,
    /// The main window paints differently after a dialog was opened and closed (D16).
    MainAfterDialog,
    /// English UI text shown in the Vietnamese UI (D17).
    Untranslated,
}

impl Check {
    const fn name(self) -> &'static str {
        match self {
            Self::TextClipped => "text-clipped",
            Self::TextOverlap => "text-overlap",
            Self::OutsideWindow => "outside-window",
            Self::MenuUnreachable => "menu-unreachable",
            Self::TextContrast => "text-contrast",
            Self::ControlContrast => "control-contrast",
            Self::LayerOrder => "layer-order",
            Self::ThemeIdentity => "theme-identity",
            Self::DialogPosition => "dialog-position",
            Self::MainAfterDialog => "main-after-dialog",
            Self::Untranslated => "untranslated",
        }
    }
    /// Likely owner: G1 = colours / Eye Comfort, G2 = layout / i18n / menus / modals.
    const fn owner(self) -> &'static str {
        match self {
            Self::TextContrast | Self::ControlContrast | Self::ThemeIdentity => "G1",
            _ => "G2",
        }
    }
}

#[derive(Clone, Debug)]
struct Finding {
    combo: String,
    screen: String,
    check: Check,
    /// Stable part (no coordinates): used to group the same finding across combinations.
    key: String,
    /// Full detail with measurements.
    detail: String,
}

#[derive(Default)]
struct Findings {
    list: Vec<Finding>,
    seen_in_combo: HashSet<(String, String, Check, String)>,
}

impl Findings {
    fn push(&mut self, combo: &str, screen: &str, check: Check, key: String, detail: String) {
        // One entry per (combo, screen, check, key): a widget repeated on a screen counts once.
        if self
            .seen_in_combo
            .insert((combo.to_owned(), screen.to_owned(), check, key.clone()))
        {
            self.list.push(Finding {
                combo: combo.to_owned(),
                screen: screen.to_owned(),
                check,
                key,
                detail,
            });
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Colour maths (WCAG 2.2 relative luminance)
// ---------------------------------------------------------------------------------------------

fn channel_lin(c: u8) -> f64 {
    let s = f64::from(c) / 255.0;
    if s <= 0.040_45 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn luminance(c: Color32) -> f64 {
    0.2126 * channel_lin(c.r()) + 0.7152 * channel_lin(c.g()) + 0.0722 * channel_lin(c.b())
}

fn contrast(a: Color32, b: Color32) -> f64 {
    let (la, lb) = (luminance(a), luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// `src` (premultiplied) over opaque `dst`.
fn over(src: Color32, dst: Color32) -> Color32 {
    let a = u32::from(src.a());
    if a == 255 {
        return src;
    }
    let k = 255 - a;
    let mix = |s: u8, d: u8| -> u8 {
        let v = u32::from(s) + (u32::from(d) * k + 127) / 255;
        u8::try_from(v.min(255)).unwrap_or(255)
    };
    Color32::from_rgb(
        mix(src.r(), dst.r()),
        mix(src.g(), dst.g()),
        mix(src.b(), dst.b()),
    )
}

fn hex(c: Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
}

// ---------------------------------------------------------------------------------------------
// Capture of one rendered screen
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct LayerCap {
    id: LayerId,
    area: Option<Rect>,
    shapes: Vec<ClippedShape>,
}

#[derive(Clone)]
struct Capture {
    screen: Rect,
    layers: Vec<LayerCap>,
    base_bg: Color32,
    /// The app caption bar strip (title + caption buttons) reserved above the shell.
    caption: Rect,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            screen: Rect::NOTHING,
            layers: Vec::new(),
            base_bg: Color32::BLACK,
            caption: Rect::NOTHING,
        }
    }
}

const ORDERS: [Order; 5] = [
    Order::Background,
    Order::Middle,
    Order::Foreground,
    Order::Tooltip,
    Order::Debug,
];

fn capture_ctx(ctx: &egui::Context) -> Capture {
    let screen = ctx.content_rect();
    let mut ids: Vec<LayerId> = vec![LayerId::background()];
    ctx.memory(|m| {
        for l in m.layer_ids() {
            if !ids.contains(&l) {
                ids.push(l);
            }
        }
    });
    // Paint order: by `Order`, then area order (as `GraphicLayers::drain`).
    let mut ordered: Vec<LayerId> = Vec::with_capacity(ids.len());
    for order in ORDERS {
        ordered.extend(ids.iter().copied().filter(|l| l.order == order));
    }
    let mut layers = Vec::with_capacity(ordered.len());
    for id in ordered {
        let shapes = ctx.graphics(|g| {
            g.get(id)
                .map_or_else(Vec::new, |pl| pl.all_entries().cloned().collect::<Vec<_>>())
        });
        if shapes.is_empty() {
            continue;
        }
        let visible = ctx.memory(|m| m.areas().is_visible(&id));
        if id != LayerId::background() && !visible {
            continue;
        }
        let area = ctx.memory(|m| m.area_rect(id.id));
        let mut shapes = shapes;
        if let Some(t) = ctx.layer_transform_to_global(id) {
            for s in &mut shapes {
                s.transform(t);
            }
        }
        layers.push(LayerCap { id, area, shapes });
    }
    Capture {
        screen,
        layers,
        base_bg: ctx.global_style().visuals.panel_fill,
        caption: Rect::NOTHING,
    }
}

// ---------------------------------------------------------------------------------------------
// Flattened primitives
// ---------------------------------------------------------------------------------------------

enum FillKind {
    Rect,
    Mesh(Arc<Mesh>),
}

struct Fill {
    z: usize,
    clip: Rect,
    bbox: Rect,
    kind: FillKind,
    color: Color32,
}

struct TextRow {
    z: usize,
    layer: usize,
    clip: Rect,
    /// Ink rect: union of the non-blank glyphs of the row.
    rect: Rect,
    text: String,
    color: Color32,
    background: Color32,
    size: f32,
}

struct StrokePrim {
    z: usize,
    layer: usize,
    clip: Rect,
    bbox: Rect,
    probe: Pos2,
    color: Color32,
    /// Rect border (control boundary) vs line icon.
    is_border: bool,
}

#[derive(Default)]
struct Prims {
    fills: Vec<Fill>,
    texts: Vec<TextRow>,
    strokes: Vec<StrokePrim>,
}

fn flatten(cap: &Capture) -> Prims {
    let mut p = Prims::default();
    let mut z = 0usize;
    for (li, layer) in cap.layers.iter().enumerate() {
        for cs in &layer.shapes {
            flatten_shape(&cs.shape, cs.clip_rect, li, &mut z, &mut p);
        }
    }
    p
}

fn mesh_is_flat_fill(m: &Mesh) -> bool {
    m.texture_id == egui::TextureId::default() && !m.indices.is_empty()
}

#[allow(clippy::too_many_lines)]
fn flatten_shape(shape: &Shape, clip: Rect, layer: usize, z: &mut usize, p: &mut Prims) {
    *z += 1;
    let zz = *z;
    match shape {
        Shape::Vec(v) => {
            for s in v {
                flatten_shape(s, clip, layer, z, p);
            }
        }
        Shape::Rect(r) => {
            if r.fill.a() > 0 && r.rect.is_positive() {
                p.fills.push(Fill {
                    z: zz,
                    clip,
                    bbox: r.rect,
                    kind: FillKind::Rect,
                    color: r.fill,
                });
            }
            if r.stroke.width >= 0.5 && r.stroke.color.a() > 0 && r.rect.is_positive() {
                p.strokes.push(StrokePrim {
                    z: zz,
                    layer,
                    clip,
                    bbox: r.rect,
                    probe: Pos2::new(r.rect.center().x, r.rect.min.y),
                    color: r.stroke.color,
                    is_border: true,
                });
            }
        }
        Shape::Mesh(m) => {
            if mesh_is_flat_fill(m) {
                let bbox = m.calc_bounds();
                if bbox.is_positive() {
                    p.fills.push(Fill {
                        z: zz,
                        clip,
                        bbox,
                        kind: FillKind::Mesh(Arc::clone(m)),
                        color: Color32::TRANSPARENT,
                    });
                }
            }
        }
        Shape::LineSegment { points, stroke } => {
            if stroke.width >= 0.5 && stroke.color.a() > 0 {
                let bbox = Rect::from_two_pos(points[0], points[1]);
                p.strokes.push(StrokePrim {
                    z: zz,
                    layer,
                    clip,
                    bbox,
                    probe: Pos2::new(
                        f32::midpoint(points[0].x, points[1].x),
                        f32::midpoint(points[0].y, points[1].y),
                    ),
                    color: stroke.color,
                    is_border: false,
                });
            }
        }
        Shape::Path(path) => {
            if let egui::epaint::ColorMode::Solid(c) = &path.stroke.color
                && path.stroke.width >= 0.5
                && c.a() > 0
                && path.points.len() >= 2
            {
                let bbox = Rect::from_points(&path.points);
                let mid = Pos2::new(
                    f32::midpoint(path.points[0].x, path.points[1].x),
                    f32::midpoint(path.points[0].y, path.points[1].y),
                );
                p.strokes.push(StrokePrim {
                    z: zz,
                    layer,
                    clip,
                    bbox,
                    probe: mid,
                    color: *c,
                    is_border: false,
                });
            }
        }
        Shape::Text(t) => {
            if t.angle.abs() > 1e-3 {
                return;
            }
            let job = &t.galley.job;
            let size = job
                .sections
                .iter()
                .map(|s| s.format.font_id.size)
                .fold(0.0f32, f32::max);
            let background = job
                .sections
                .first()
                .map_or(Color32::TRANSPARENT, |s| s.format.background);
            for row in &t.galley.rows {
                let mut ink: Option<Rect> = None;
                let mut text = String::new();
                let mut color: Option<Color32> = None;
                for g in &row.row.glyphs {
                    text.push(g.chr);
                    if g.chr.is_whitespace() {
                        continue;
                    }
                    let gr = Rect::from_min_size(
                        Pos2::new(
                            t.pos.x + row.pos.x + g.pos.x,
                            t.pos.y + row.pos.y + g.pos.y - g.font_ascent,
                        ),
                        Vec2::new(g.advance_width, g.font_height),
                    );
                    ink = Some(ink.map_or(gr, |r| r.union(gr)));
                    if color.is_none() {
                        color = row
                            .row
                            .visuals
                            .mesh
                            .vertices
                            .get(g.first_vertex as usize)
                            .map(|v| v.color);
                    }
                }
                let Some(rect) = ink else {
                    continue;
                };
                let mut c = color.unwrap_or(t.fallback_color);
                if c == Color32::PLACEHOLDER {
                    c = t.fallback_color;
                }
                if let Some(o) = t.override_text_color {
                    c = o;
                }
                if t.opacity_factor < 1.0 {
                    c = c.gamma_multiply(t.opacity_factor);
                }
                if c.a() == 0 {
                    continue;
                }
                p.texts.push(TextRow {
                    z: zz,
                    layer,
                    clip,
                    rect,
                    text: text.trim().to_owned(),
                    color: c,
                    background,
                    size,
                });
            }
        }
        _ => {}
    }
}

fn point_in_tri(pt: Pos2, v0: Pos2, v1: Pos2, v2: Pos2) -> bool {
    let side = |p1: Pos2, p2: Pos2, p3: Pos2| {
        (p1.x - p3.x) * (p2.y - p3.y) - (p2.x - p3.x) * (p1.y - p3.y)
    };
    let d1 = side(pt, v0, v1);
    let d2 = side(pt, v1, v2);
    let d3 = side(pt, v2, v0);
    let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(neg && pos)
}

/// Opaque colour under `p` from every fill painted before `z`.
fn bg_at(prims: &Prims, base: Color32, p: Pos2, z: usize) -> Color32 {
    let mut c = base;
    for f in &prims.fills {
        if f.z >= z {
            break;
        }
        if !f.clip.contains(p) || !f.bbox.contains(p) {
            continue;
        }
        match &f.kind {
            FillKind::Rect => c = over(f.color, c),
            FillKind::Mesh(m) => {
                for tri in m.indices.as_chunks::<3>().0 {
                    let v0 = &m.vertices[tri[0] as usize];
                    let v1 = &m.vertices[tri[1] as usize];
                    let v2 = &m.vertices[tri[2] as usize];
                    if point_in_tri(p, v0.pos, v1.pos, v2.pos) {
                        if v0.color.a() > 0 {
                            c = over(v0.color, c);
                        }
                        break;
                    }
                }
            }
        }
    }
    c
}

// ---------------------------------------------------------------------------------------------
// Checks on one screen
// ---------------------------------------------------------------------------------------------

/// Interactive accesskit node of a screen.
struct NodeInfo {
    role: String,
    label: String,
    rect: Rect,
    disabled: bool,
    /// Index into the screen's accesskit windows (dialogs); `None` = main window / popups.
    window: Option<usize>,
}

const INTERACTIVE_ROLES: &[&str] = &[
    "Button",
    "CheckBox",
    "RadioButton",
    "ComboBox",
    "TextInput",
    "MultilineTextInput",
    "SearchInput",
    "Slider",
    "SpinButton",
    "MenuItem",
    "MenuItemCheckBox",
    "MenuItemRadio",
    "Link",
    "Tab",
    "ToggleButton",
    "Switch",
    "ListBoxOption",
];

fn walk_nodes(
    n: &egui_kittest::Node<'_>,
    ppp: f32,
    window: Option<usize>,
    nodes: &mut Vec<NodeInfo>,
    windows: &mut Vec<(String, Rect)>,
) {
    let a = n.accesskit_node();
    let role = format!("{:?}", a.role());
    let mut window = window;
    if let Some(bb) = a.bounding_box() {
        #[expect(clippy::cast_possible_truncation)]
        let rect = Rect::from_min_max(
            Pos2::new(bb.x0 as f32 / ppp, bb.y0 as f32 / ppp),
            Pos2::new(bb.x1 as f32 / ppp, bb.y1 as f32 / ppp),
        );
        let label = a.label().unwrap_or_default();
        if role == "Window" {
            windows.push((label, rect));
            window = Some(windows.len() - 1);
        } else if INTERACTIVE_ROLES.contains(&role.as_str()) {
            nodes.push(NodeInfo {
                role,
                label,
                rect,
                disabled: a.is_disabled(),
                window,
            });
        }
    }
    for c in n.children() {
        walk_nodes(&c, ppp, window, nodes, windows);
    }
}

/// Interactive nodes (with the index of the accesskit `Window` they belong to) and windows.
fn collect_nodes(h: &Harness<'_>) -> (Vec<NodeInfo>, Vec<(String, Rect)>) {
    let mut nodes = Vec::new();
    let mut windows = Vec::new();
    let ppp = h.ctx.pixels_per_point();
    walk_nodes(&h.root(), ppp, None, &mut nodes, &mut windows);
    (nodes, windows)
}

#[expect(clippy::cast_possible_truncation)]
fn node_key(n: &NodeInfo) -> (String, String, [i32; 4]) {
    (
        n.role.clone(),
        n.label.clone(),
        [
            n.rect.min.x.round() as i32,
            n.rect.min.y.round() as i32,
            n.rect.max.x.round() as i32,
            n.rect.max.y.round() as i32,
        ],
    )
}

fn short(s: &str) -> String {
    let t: String = s.chars().take(48).collect();
    if t.len() < s.len() {
        format!("{t}…")
    } else {
        t
    }
}

struct ScreenCtx<'a> {
    combo: &'a str,
    screen: &'a str,
    /// Layers that belong to the dialog / popup this screen opened (not in the main screen).
    new_layers: &'a HashSet<LayerId>,
    /// Check only shapes / widgets of `new_layers` (the main window is checked on `main`).
    own_only: bool,
    grid_rect: Option<Rect>,
    /// Localized footer button labels (OK, Cancel, Apply, Close, ...).
    footer: &'a [String],
    /// Screen is an open popup (combo list): check only widgets inside the new layers.
    popup_mode: bool,
    /// Vietnamese run: English catalog strings whose Vietnamese text differs (D17).
    untranslated: Option<&'a HashSet<String>>,
}

#[allow(clippy::too_many_lines)]
fn check_screen(
    sc: &ScreenCtx<'_>,
    cap: &Capture,
    nodes: &[NodeInfo],
    windows: &[(String, Rect)],
    layer_at: &dyn Fn(Pos2) -> Option<LayerId>,
    out: &mut Findings,
) {
    let prims = flatten(cap);
    let screen = cap.screen;
    // A combo list screen re-checks only the list; its dialog was checked on its own screen.
    let windows: &[(String, Rect)] = if sc.popup_mode { &[] } else { windows };
    // WCAG exempts inactive controls: text inside a disabled widget is skipped.
    let disabled_rects: Vec<Rect> = nodes
        .iter()
        .filter(|n| n.disabled)
        .map(|n| n.rect.expand(1.0))
        .collect();
    let own = |li: usize| !sc.own_only || sc.new_layers.contains(&cap.layers[li].id);
    let popup_areas: Vec<Rect> = cap
        .layers
        .iter()
        .filter(|l| sc.new_layers.contains(&l.id))
        .filter_map(|l| l.area)
        .collect();
    // Widgets this screen is about: dialog widgets on dialog screens, popup widgets on menu /
    // combo-list screens, main-window widgets on `main`.
    let mine = |n: &NodeInfo| match n.window {
        _ if sc.popup_mode => popup_areas.iter().any(|a| a.contains(n.rect.center())),
        Some(_) => sc.own_only,
        None if sc.own_only => {
            windows.is_empty() && popup_areas.iter().any(|a| a.contains(n.rect.center()))
        }
        None => true,
    };
    let mut push = |check: Check, key: String, detail: String| {
        out.push(sc.combo, sc.screen, check, key, detail);
    };

    // ---- text-clipped / text-contrast -------------------------------------------------------
    let mut grid_cut: Vec<String> = Vec::new();
    for t in &prims.texts {
        let vis = t.rect.intersect(t.clip).intersect(screen);
        if !own(t.layer) || !vis.is_positive() || vis.width() < 1.0 || vis.height() < 1.0 {
            continue;
        }
        let in_grid = sc.grid_rect.is_some_and(|g| g.contains(t.rect.center()));
        let dialog_edge = windows
            .iter()
            .map(|w| w.1)
            .find(|r| r.contains(t.rect.center()))
            .unwrap_or(screen);
        let cut_l = vis.min.x - t.rect.min.x;
        let cut_r = t.rect.max.x - vis.max.x;
        let cut_t = vis.min.y - t.rect.min.y;
        let cut_b = t.rect.max.y - vis.max.y;
        let h = t.rect.height();
        // Horizontal: any cut > 2 pt outside the grid (grid cells truncate long text by design,
        // like Aegisub). Vertical: cut at the window / dialog edge, or cut on both top and bottom by
        // a box lower than the text (a scroll viewport cuts only one side).
        if in_grid && cut_r > 2.0 && !t.text.ends_with('…') && !t.text.ends_with("...") {
            grid_cut.push(t.text.clone());
        }
        // Grid cells hold subtitle data, which is not catalog text; the header row is UI text.
        if let Some(en) = sc.untranslated
            && en.contains(t.text.as_str())
        {
            push(
                Check::Untranslated,
                format!("\"{}\"", short(&t.text)),
                format!(
                    "English UI text \"{}\" shown in the Vietnamese UI at ({:.0},{:.0})",
                    short(&t.text),
                    t.rect.min.x,
                    t.rect.min.y
                ),
            );
        }
        let horiz = !in_grid && cut_l.max(cut_r) > 2.0;
        let at_edge = |y: f32| {
            (y - screen.max.y).abs() < 1.5
                || (y - screen.min.y).abs() < 1.5
                || (y - dialog_edge.max.y).abs() < 1.5
                || (y - dialog_edge.min.y).abs() < 1.5
        };
        let vert = (cut_b > h * 0.25 && at_edge(vis.max.y))
            || (cut_t > h * 0.25 && at_edge(vis.min.y))
            || (cut_t > 1.0 && cut_b > 1.0 && (cut_t + cut_b) > h * 0.2);
        if horiz || vert {
            let dir = match (horiz, vert) {
                (true, true) => "both",
                (true, false) => "horizontal",
                _ => "vertical",
            };
            push(
                Check::TextClipped,
                format!("{dir}: \"{}\"", short(&t.text)),
                format!(
                    "{dir} \"{}\" text {:.0}x{:.0}@({:.0},{:.0}) visible {:.0}x{:.0}",
                    short(&t.text),
                    t.rect.width(),
                    t.rect.height(),
                    t.rect.min.x,
                    t.rect.min.y,
                    vis.width(),
                    vis.height()
                ),
            );
        }

        // Contrast.
        let probe = vis.center();
        let mut bg = bg_at(&prims, cap.base_bg, probe, t.z);
        if t.background.a() > 0 {
            bg = over(t.background, bg);
        }
        let fg = over(t.color, bg);
        let ratio = contrast(fg, bg);
        let need = if t.size >= 24.0 { 3.0 } else { 4.5 };
        if ratio + 1e-6 < need && !disabled_rects.iter().any(|r| r.contains(probe)) {
            push(
                Check::TextContrast,
                format!("text {} on {}", hex(fg), hex(bg)),
                format!(
                    "\"{}\" {} on {} = {ratio:.2}:1 (< {need}:1){}",
                    short(&t.text),
                    hex(fg),
                    hex(bg),
                    if in_grid { " [grid]" } else { "" }
                ),
            );
        }
    }

    if !grid_cut.is_empty() {
        grid_cut.sort();
        grid_cut.dedup();
        push(
            Check::TextClipped,
            "grid cells cut without an ellipsis".to_owned(),
            format!(
                "{} grid cell text(s) cut at the column edge without \"…\" (D19), e.g. {}",
                grid_cut.len(),
                grid_cut
                    .iter()
                    .take(4)
                    .map(|t| format!("\"{}\"", short(t)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        );
    }

    // ---- text-overlap (same layer) ------------------------------------------------------------
    let mut vis_rows: Vec<(usize, Rect)> = prims
        .texts
        .iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let v = t.rect.intersect(t.clip).intersect(screen);
            (v.is_positive() && v.width() >= 1.0 && v.height() >= 1.0).then_some((i, v))
        })
        .collect();
    vis_rows.sort_by(|a, b| a.1.min.y.total_cmp(&b.1.min.y));
    for i in 0..vis_rows.len() {
        let (ia, ra) = vis_rows[i];
        for &(ib, rb) in &vis_rows[i + 1..] {
            if rb.min.y >= ra.max.y {
                break;
            }
            let (ta, tb) = (&prims.texts[ia], &prims.texts[ib]);
            if ta.layer != tb.layer || !own(ta.layer) {
                continue;
            }
            let x = ra.intersect(rb);
            if !x.is_positive() {
                continue;
            }
            let hmin = ra.height().min(rb.height());
            if x.width() <= 2.0 || x.height() <= hmin * 0.35 {
                continue;
            }
            // Same text drawn twice at the same place (shadow / emboss) is not an overlap.
            if ta.text == tb.text && (ra.min - rb.min).length() < 3.0 {
                continue;
            }
            let (a, b) = if ta.text <= tb.text {
                (&ta.text, &tb.text)
            } else {
                (&tb.text, &ta.text)
            };
            push(
                Check::TextOverlap,
                format!("\"{}\" x \"{}\"", short(a), short(b)),
                format!(
                    "\"{}\" over \"{}\" overlap {:.0}x{:.0} at ({:.0},{:.0})",
                    short(a),
                    short(b),
                    x.width(),
                    x.height(),
                    x.min.x,
                    x.min.y
                ),
            );
        }
    }

    // ---- outside-window: dialogs / popups and their widgets ----------------------------------
    let inside = |inner: Rect, outer: Rect| {
        inner.min.x >= outer.min.x - 1.0
            && inner.min.y >= outer.min.y - 1.0
            && inner.max.x <= outer.max.x + 1.0
            && inner.max.y <= outer.max.y + 1.0
    };
    for (label, r) in windows {
        if !inside(*r, screen) {
            push(
                Check::OutsideWindow,
                format!("dialog \"{}\"", short(label)),
                format!(
                    "dialog \"{}\" rect ({:.0},{:.0})-({:.0},{:.0}) exceeds window {:.0}x{:.0}",
                    short(label),
                    r.min.x,
                    r.min.y,
                    r.max.x,
                    r.max.y,
                    screen.width(),
                    screen.height()
                ),
            );
        }
    }
    for (li, l) in cap.layers.iter().enumerate() {
        let _ = li;
        if !sc.new_layers.contains(&l.id) {
            continue;
        }
        if let Some(a) = l.area
            && a.is_positive()
            && !inside(a, screen)
        {
            let kind = if sc.screen.starts_with("menu:") {
                "menu popup"
            } else {
                "layer"
            };
            push(
                Check::OutsideWindow,
                format!("{kind} {:?}", l.id.order),
                format!(
                    "{kind} {:?} area ({:.0},{:.0})-({:.0},{:.0}) exceeds window {:.0}x{:.0}",
                    l.id.order,
                    a.min.x,
                    a.min.y,
                    a.max.x,
                    a.max.y,
                    screen.width(),
                    screen.height()
                ),
            );
        }
    }
    let mut footer_seen = vec![false; windows.len()];
    for n in nodes {
        if n.label.starts_with("Resize window") || n.rect.area() <= 0.0 {
            continue;
        }
        if !mine(n) {
            continue;
        }
        let (container, container_name) = match n.window {
            Some(w) if !sc.popup_mode => (windows[w].1.intersect(screen), windows[w].0.as_str()),
            _ => (screen, "window"),
        };
        let is_footer = n.window.is_some() && sc.footer.contains(&n.label);
        if let (true, Some(w)) = (is_footer, n.window) {
            footer_seen[w] = true;
        }
        // Content fully outside its container is scrolled out (scroll areas keep it in the
        // tree); flag a widget that is cut, or any footer button that is not fully visible.
        let cut = n.rect.intersects(container) && !inside(n.rect, container);
        if cut || (is_footer && !inside(n.rect, container)) {
            push(
                Check::OutsideWindow,
                format!(
                    "{} \"{}\" in {}",
                    n.role,
                    short(&n.label),
                    short(container_name)
                ),
                format!(
                    "{} \"{}\" ({:.0},{:.0})-({:.0},{:.0}) not inside {} ({:.0},{:.0})-({:.0},{:.0})",
                    n.role,
                    short(&n.label),
                    n.rect.min.x,
                    n.rect.min.y,
                    n.rect.max.x,
                    n.rect.max.y,
                    short(container_name),
                    container.min.x,
                    container.min.y,
                    container.max.x,
                    container.max.y
                ),
            );
        }
    }
    if sc.own_only && !sc.popup_mode {
        for (w, seen) in footer_seen.iter().enumerate() {
            if !seen {
                push(
                    Check::OutsideWindow,
                    format!(
                        "dialog \"{}\" has no visible footer button",
                        short(&windows[w].0)
                    ),
                    format!(
                        "dialog \"{}\": none of OK / Cancel / Apply / Close found",
                        short(&windows[w].0)
                    ),
                );
            }
        }
    }

    // ---- control-contrast: strokes inside interactive widgets --------------------------------
    for s in &prims.strokes {
        if !own(s.layer) {
            continue;
        }
        let Some(n) = nodes.iter().find(|n| {
            !n.disabled
                && mine(n)
                && n.rect.expand(1.0).contains(s.bbox.center())
                && matches!(
                    n.role.as_str(),
                    "CheckBox" | "RadioButton" | "ComboBox" | "TextInput" | "Slider" | "SpinButton"
                )
        }) else {
            continue;
        };
        if !s.clip.contains(s.probe) || !screen.contains(s.probe) {
            continue;
        }
        let bg = bg_at(&prims, cap.base_bg, s.probe, s.z);
        let fg = over(s.color, bg);
        let ratio = contrast(fg, bg);
        if ratio < 3.0 {
            // A border only matters when the control's own fill does not already stand out.
            if s.is_border {
                let outside = Pos2::new(s.bbox.min.x - 2.0, s.bbox.center().y);
                let outer_bg = bg_at(&prims, cap.base_bg, outside, s.z);
                let inner = bg_at(&prims, cap.base_bg, s.bbox.center(), usize::MAX);
                let border_vs_outer = contrast(fg, outer_bg);
                if border_vs_outer >= 3.0 || contrast(inner, outer_bg) >= 3.0 {
                    continue;
                }
            }
            push(
                Check::ControlContrast,
                format!(
                    "{} {} {} on {}",
                    n.role,
                    if s.is_border { "border" } else { "icon" },
                    hex(fg),
                    hex(bg)
                ),
                format!(
                    "{} {} \"{}\" {} on {} = {ratio:.2}:1 (< 3:1)",
                    n.role,
                    if s.is_border { "border" } else { "icon" },
                    short(&n.label),
                    hex(fg),
                    hex(bg)
                ),
            );
        }
    }

    // ---- layer-order ---------------------------------------------------------------------------
    // Every new popup must be above every new dialog layer it overlaps, and every dialog must
    // receive the clicks at its own centre.
    let new_idx: Vec<usize> = cap
        .layers
        .iter()
        .enumerate()
        .filter(|(_, l)| sc.new_layers.contains(&l.id))
        .map(|(i, _)| i)
        .collect();
    for (label, r) in windows {
        let c = r.center();
        if !screen.contains(c) {
            continue;
        }
        let top = layer_at(c);
        let owner = cap
            .layers
            .iter()
            .rev()
            .find(|l| l.area.is_some_and(|a| a.contains(c)) && l.id.order != Order::Tooltip);
        if let (Some(top), Some(owner)) = (top, owner)
            && top != owner.id
            && owner.id.order != Order::Background
        {
            push(
                Check::LayerOrder,
                format!("dialog \"{}\" does not get its clicks", short(label)),
                format!(
                    "dialog \"{}\": top layer at centre is {:?}, painted top is {:?}",
                    short(label),
                    top.order,
                    owner.id.order
                ),
            );
        }
    }
    // Dialogs and popups must not cover the app caption bar (title, minimize / maximize / close).
    let caption = cap.caption;
    if caption.is_positive() {
        let mut covers = |what: String, r: Rect| {
            let x = r.intersect(caption);
            if x.is_positive() && x.height() > 1.0 {
                let buttons = Rect::from_min_max(
                    Pos2::new(caption.max.x - 3.0 * 46.0, caption.min.y),
                    caption.max,
                );
                let on_buttons = r.intersects(buttons);
                push(
                    Check::LayerOrder,
                    format!(
                        "{what} covers the app caption bar{}",
                        if on_buttons {
                            " incl. caption buttons"
                        } else {
                            ""
                        }
                    ),
                    format!(
                        "{what} ({:.0},{:.0})-({:.0},{:.0}) covers caption bar 0..{:.0}{}",
                        r.min.x,
                        r.min.y,
                        r.max.x,
                        r.max.y,
                        caption.max.y,
                        if on_buttons {
                            " and the minimize / maximize / close buttons"
                        } else {
                            ""
                        }
                    ),
                );
            }
        };
        if sc.own_only && !sc.popup_mode {
            for (label, r) in windows {
                covers(format!("dialog \"{}\"", short(label)), *r);
            }
            if windows.is_empty() {
                for l in cap.layers.iter().filter(|l| sc.new_layers.contains(&l.id)) {
                    if let Some(a) = l.area {
                        covers(format!("{:?} popup", l.id.order), a);
                    }
                }
            }
        } else if sc.popup_mode {
            for l in cap.layers.iter().filter(|l| sc.new_layers.contains(&l.id)) {
                if let Some(a) = l.area {
                    covers("combo list".to_owned(), a);
                }
            }
        }
    }
    for &pi in &new_idx {
        let p = &cap.layers[pi];
        let Some(pa) = p.area else { continue };
        for (di, d) in cap.layers.iter().enumerate() {
            if di <= pi || sc.new_layers.contains(&d.id) && di == pi {
                continue;
            }
            let Some(da) = d.area else { continue };
            // A later (higher) layer that is not part of this screen's own stack covers the popup.
            if sc.new_layers.contains(&d.id) || d.id.order == Order::Background {
                continue;
            }
            if pa.intersects(da) && da.intersect(pa).area() > 4.0 {
                push(
                    Check::LayerOrder,
                    format!("{:?} layer under {:?} layer", p.id.order, d.id.order),
                    format!(
                        "new {:?} layer ({:.0},{:.0})-({:.0},{:.0}) is painted under {:?} layer",
                        p.id.order, pa.min.x, pa.min.y, pa.max.x, pa.max.y, d.id.order
                    ),
                );
            }
        }
    }
}

/// Theme-level WCAG 1.4.11 checks on the egui visuals and icon palette (same for every screen).
fn check_visuals(
    combo: &str,
    ctx: &egui::Context,
    pal: &theme::Palette,
    icon: &ui_theme::icon_atlas::IconColors,
    out: &mut Findings,
) {
    let v = ctx.global_style().visuals.clone();
    let mut push = |what: &str, fg: Color32, bg: Color32, need: f64| {
        let fg = over(fg, bg);
        let r = contrast(fg, bg);
        if r + 1e-6 < need {
            out.push(
                combo,
                "theme-visuals",
                Check::ControlContrast,
                format!("{what} {} on {}", hex(fg), hex(bg)),
                format!("{what} {} on {} = {r:.2}:1 (< {need}:1)", hex(fg), hex(bg)),
            );
        }
    };
    let window = v.window_fill;
    let panel = v.panel_fill;
    // Text input boundary: its fill or its border must stand out from the dialog.
    let te_bg = v.text_edit_bg_color();
    let te_border = v.widgets.inactive.bg_stroke.color;
    if contrast(over(te_bg, window), window) < 3.0 {
        push("text input border (inactive)", te_border, window, 3.0);
    }
    // Checkbox / radio box: border or fill vs dialog background; check mark vs box fill.
    let box_fill = over(v.widgets.inactive.bg_fill, window);
    if contrast(box_fill, window) < 3.0 {
        push(
            "checkbox/radio box border (inactive)",
            v.widgets.inactive.bg_stroke.color,
            window,
            3.0,
        );
    }
    push(
        "check mark / combo arrow (inactive)",
        v.widgets.inactive.fg_stroke.color,
        box_fill,
        3.0,
    );
    push(
        "focus ring (selection stroke)",
        v.selection.stroke.color,
        panel,
        3.0,
    );
    push(
        "hovered widget text",
        v.widgets.hovered.fg_stroke.color,
        over(v.widgets.hovered.weak_bg_fill, panel),
        4.5,
    );
    push(
        "active widget text",
        v.widgets.active.fg_stroke.color,
        over(v.widgets.active.weak_bg_fill, panel),
        4.5,
    );
    push(
        "selected text on selection",
        v.selection.stroke.color,
        over(v.selection.bg_fill, panel),
        4.5,
    );
    push("error text", v.error_fg_color, window, 4.5);
    push("warning text", v.warn_fg_color, window, 4.5);
    push("hyperlink", v.hyperlink_color, window, 4.5);
    push(
        "slider rail / separator (noninteractive stroke)",
        v.widgets.noninteractive.bg_stroke.color,
        window,
        3.0,
    );
    for (name, c) in [
        ("icon fg", icon.fg),
        ("icon muted", icon.muted),
        ("icon cyber", icon.cyber),
        ("icon blue", icon.blue),
        ("icon emerald", icon.emerald),
        ("icon violet", icon.violet),
        ("icon warn", icon.warn),
        ("icon err", icon.err),
    ] {
        // Icons sit on the toolbar / menu surface under the atlas' own translucent tint.
        for (surface, bg) in [("toolbar", pal.toolbar_bg), ("menu", pal.menu_bg)] {
            let bg = over(icon.panel_fill, ui_theme::rgba(bg));
            push(&format!("{name} on {surface}"), c, bg, 3.0);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Driving the shell
// ---------------------------------------------------------------------------------------------

const LONG_VI: [&str; 6] = [
    "Đây là một dòng phụ đề tiếng Việt rất dài để kiểm tra việc cắt chữ, xuống hàng và dấu thanh: ằ ẵ ặ ẩ ỗ ữ ự ỳ ỹ.",
    "Nguyễn Thị Hồng Nhung nói rằng trời hôm nay đẹp quá, chúng ta hãy cùng nhau đi dạo dọc bờ sông Hương nhé!",
    "{\\an8\\fs48\\c&H00FFFF&}Thử nghiệm thẻ định dạng và dấu tiếng Việt khó: Ỷ Ỵ Ừ Ở Ợ Ấ Ầ Ẩ Ẫ Ậ Ắ Ằ Ẳ Ẵ Ặ.",
    "Short line",
    "Dòng chú thích (comment) cũng rất dài để xem lưới có cắt đúng chỗ hay không khi cửa sổ thu nhỏ hết cỡ.",
    "Lời bài hát karaoke: {\\k20}Hồ {\\k30}Gươm {\\k25}xanh {\\k40}ngắt {\\k35}một {\\k50}màu.",
];

fn make_script() -> ScriptFile {
    let mut s = String::from(
        "[Script Info]\nTitle: W22 sweep\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n\
         [V4+ Styles]\n\
         Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\
         Style: Tên kiểu tiếng Việt rất dài,Arial,40,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );
    for i in 0..40usize {
        let text = LONG_VI[i % LONG_VI.len()];
        let kind = if i % LONG_VI.len() == 4 {
            "Comment"
        } else {
            "Dialogue"
        };
        let style = if i % 3 == 1 {
            "Tên kiểu tiếng Việt rất dài"
        } else {
            "Default"
        };
        let start = i * 2;
        let _ = writeln!(
            s,
            "{kind}: 0,0:{:02}:{:02}.00,0:{:02}:{:02}.50,{style},Người nói {i},0,0,0,,{text}",
            start / 60,
            start % 60,
            (start + 1) / 60,
            (start + 1) % 60
        );
    }
    ass_core::parse_ass(&s).value
}

#[derive(Clone)]
enum Screen {
    Main,
    Menu(usize),
    Prefs(PrefsPage),
    Dialog(&'static str),
}

impl Screen {
    fn name(&self) -> String {
        match self {
            Self::Main => "main".to_owned(),
            Self::Menu(i) => format!("menu:{}", TOP_MENUS[*i].trim_start_matches("menu-")),
            Self::Prefs(p) => format!("prefs:{p:?}"),
            Self::Dialog(d) => format!("dialog:{d}"),
        }
    }
}

fn all_screens() -> Vec<Screen> {
    let mut v = vec![Screen::Main];
    v.extend((0..TOP_MENUS.len()).map(Screen::Menu));
    v.extend(PrefsPage::ALL.iter().copied().map(Screen::Prefs));
    for d in [
        "hotkeys",
        "style-editor",
        "style-manager",
        "export",
        "properties",
        "mkv-import",
        "choose-encoding",
        "crash-recovery",
    ] {
        v.push(Screen::Dialog(d));
    }
    v
}

struct Rig {
    shell: Rc<RefCell<AppShell>>,
    harness: Harness<'static>,
    capture_on: Rc<Cell<bool>>,
    captured: Rc<RefCell<Capture>>,
}

fn make_rig(theme: ThemeSpec, locale: Locale, size: [f32; 2], scale: f32, png: bool) -> Rig {
    let shell = Rc::new(RefCell::new(AppShell::new(make_script())));
    {
        let mut s = shell.borrow_mut();
        s.headless_no_rfd = true;
        s.local_now_minutes = Some(12 * 60);
        s.set_locale(locale);
        s.set_theme(theme);
        s.doc.set_selection(Some(1), &[1, 2]);
    }
    let capture_on = Rc::new(Cell::new(false));
    let captured = Rc::new(RefCell::new(Capture::default()));
    let (s_ui, c_on, c_out) = (
        Rc::clone(&shell),
        Rc::clone(&capture_on),
        Rc::clone(&captured),
    );
    let builder = Harness::builder()
        // Size in logical points; the scale is the native pixels-per-point (100-200 % DPI).
        .with_size(Vec2::new(size[0], size[1]))
        .with_pixels_per_point(scale)
        .with_max_steps(24)
        .with_accessibility_check(false);
    let builder = if png { builder.wgpu() } else { builder };
    let harness = builder.build_ui(move |ui| {
        ui.ctx()
            .set_missing_glyph_policy(egui::MissingGlyphPolicy::Tofu);
        // The app draws its own Win32 caption bar (title + minimize / maximize / close) above
        // the shell (`app::render_windows_caption_bar`); reserve the same strip here so dialogs
        // and popups that cover it are caught (D2-D4).
        let caption_h = ui_shell::caption_bar_height(s_ui.borrow().grid.row_height);
        let fill = ui.visuals().panel_fill;
        let mut caption = Rect::NOTHING;
        egui::Panel::top("w22_caption_bar")
            .exact_size(caption_h)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(fill))
            .show(ui, |ui| caption = ui.max_rect());
        s_ui.borrow_mut().show(ui, None, None, &ZeroClock);
        if c_on.get() {
            let mut cap = capture_ctx(ui.ctx());
            cap.caption = caption;
            *c_out.borrow_mut() = cap;
        }
    });
    Rig {
        shell,
        harness,
        capture_on,
        captured,
    }
}

fn close_everything(rig: &mut Rig) {
    rig.harness.key_press(Key::Escape);
    rig.harness.run_steps(1);
    {
        let mut s = rig.shell.borrow_mut();
        if !s.discard_unapplied_preferences() {
            s.dialogs.open = None;
        }
        s.pending_commands.clear();
    }
    rig.harness.remove_cursor();
    rig.harness.run_steps(1);
}

/// Opens `screen`; returns `false` when it cannot be reached headless.
fn open_screen(rig: &mut Rig, screen: &Screen) -> bool {
    match screen {
        Screen::Main => true,
        Screen::Menu(i) => {
            let label = rig
                .shell
                .borrow()
                .catalog
                .get(TOP_MENUS[*i])
                .map(str::to_owned);
            let Some(label) = label else { return false };
            let Some(node) = rig.harness.query_all_by_label(&label).next() else {
                return false;
            };
            node.click();
            true
        }
        Screen::Prefs(page) => {
            {
                let mut s = rig.shell.borrow_mut();
                s.execute_command("app/options");
                s.prefs_dialog.active_page = *page;
            }
            true
        }
        Screen::Dialog(d) => {
            let mut s = rig.shell.borrow_mut();
            match *d {
                "hotkeys" => s.execute_command("app/hotkeys"),
                "style-editor" => s.execute_command("tool/style_editor"),
                "style-manager" => s.execute_command("tool/styles_manager"),
                "export" => s.execute_command("subtitle/export"),
                "properties" => s.execute_command("subtitle/properties"),
                "mkv-import" => s.dialogs.open = Some(ActiveDialog::MkvImport),
                "choose-encoding" => {
                    s.choose_encoding.file_path =
                        PathBuf::from(r"C:\Phim\Tập 01 - Phụ đề tiếng Việt rất dài.ass");
                    "windows-1258".clone_into(&mut s.choose_encoding.detected_name);
                    "windows-1258".clone_into(&mut s.choose_encoding.selected_encoding);
                    s.choose_encoding.preview_lines =
                        LONG_VI.iter().map(|l| (*l).to_owned()).collect();
                    s.dialogs.open = Some(ActiveDialog::ChooseEncoding);
                }
                "crash-recovery" => {
                    s.dialogs.recovery_files = vec![
                        "Tập 01 - Phụ đề tiếng Việt rất dài.2026-12-14-10-00-00.autosave.ass"
                            .to_owned(),
                        "Episode 02.2026-12-13-22-15-30.autosave.ass".to_owned(),
                    ];
                    s.dialogs.open = Some(ActiveDialog::CrashRecovery);
                }
                _ => return false,
            }
            s.dialogs.open.is_some()
        }
    }
}

/// Menu items laid out beyond the window edge: flag them unless the popup scrolls.
fn check_menu_reachable(
    rig: &mut Rig,
    combo: &str,
    screen: &str,
    cap: &Capture,
    new_layers: &HashSet<LayerId>,
    nodes: &[NodeInfo],
    findings: &mut Findings,
) {
    let areas: Vec<Rect> = cap
        .layers
        .iter()
        .filter(|l| new_layers.contains(&l.id))
        .filter_map(|l| l.area)
        .collect();
    let win = cap.screen;
    let in_popup = |r: Rect| areas.iter().any(|a| a.contains(r.center()));
    let hidden: Vec<&NodeInfo> = nodes
        .iter()
        .filter(|n| n.window.is_none() && in_popup(n.rect))
        .filter(|n| n.rect.max.y > win.max.y + 1.0 || n.rect.max.x > win.max.x + 1.0)
        .collect();
    let Some(first) = hidden.first() else {
        return;
    };
    // Scroll probe: wheel over the visible part of the popup; a scrollable menu moves its items.
    let Some(area) = areas.iter().find(|a| a.contains(first.rect.center())) else {
        return;
    };
    let probe = area.intersect(win).center();
    rig.harness.event(egui::Event::PointerMoved(probe));
    rig.harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, -400.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: egui::Modifiers::NONE,
    });
    rig.harness.run_steps(4);
    let (after, _) = collect_nodes(&rig.harness);
    let moved = after
        .iter()
        .any(|n| n.label == first.label && n.rect.min.y < first.rect.min.y - 1.0);
    if moved {
        return;
    }
    let labels: Vec<String> = hidden.iter().take(8).map(|n| short(&n.label)).collect();
    findings.push(
        combo,
        screen,
        Check::MenuUnreachable,
        format!("{} item(s) beyond window", hidden.len()),
        format!(
            "{} item(s) laid out past the {:.0}x{:.0} window, popup does not scroll: {}",
            hidden.len(),
            win.width(),
            win.height(),
            labels.join(" | ")
        ),
    );
}

fn click_at(h: &Harness<'_>, pos: Pos2) {
    h.event(egui::Event::PointerMoved(pos));
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        });
    }
}

fn settle_and_capture(rig: &mut Rig) -> Capture {
    rig.harness.run_steps(2);
    rig.capture_on.set(true);
    rig.harness.run_steps(1);
    rig.capture_on.set(false);
    rig.captured.borrow().clone()
}

struct RunOpts {
    out_dir: Option<PathBuf>,
    /// Render PNG evidence into `out_dir` (`HLOUIS_W22_SWEEP_PNG=1`).
    png: bool,
}

struct PngState {
    saved_keys: HashSet<(String, Check, String)>,
    count: usize,
}

fn save_png(rig: &mut Rig, dir: &Path, name: &str) {
    match rig.harness.render() {
        Ok(img) => {
            let path = dir.join(format!("{name}.png"));
            let file = match std::fs::File::create(&path) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("png create {}: {e}", path.display());
                    return;
                }
            };
            let mut enc =
                png::Encoder::new(std::io::BufWriter::new(file), img.width(), img.height());
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.set_compression(png::Compression::High);
            match enc.write_header() {
                Ok(mut w) => {
                    if let Err(e) = w.write_image_data(img.as_raw()) {
                        eprintln!("png write {}: {e}", path.display());
                    }
                }
                Err(e) => eprintln!("png header {}: {e}", path.display()),
            }
        }
        Err(e) => eprintln!("render {name}: {e}"),
    }
}

fn safe_name(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn run_theme_lang(
    theme_name: &str,
    theme: ThemeSpec,
    lang_name: &str,
    locale: Locale,
    filter: Option<&str>,
    opts: &RunOpts,
    findings: &mut Findings,
    png_state: &mut PngState,
    unreachable: &mut BTreeSet<String>,
) -> usize {
    let combos: Vec<(String, [f32; 2], f32)> = SIZES
        .iter()
        .flat_map(|&(sn, sz)| {
            SCALES
                .iter()
                .map(move |&sc| (format!("{theme_name}-{lang_name}-{sn}-{sc}"), sz, sc))
        })
        .chain(
            // Below-minimum geometry once per theme and language (not repeated for Eye Comfort).
            (!theme_name.contains("Eye")).then(|| {
                let (sn, sz, sc) = BELOW_MIN;
                (format!("{theme_name}-{lang_name}-{sn}-{sc}"), sz, sc)
            }),
        )
        .filter(|(n, _, _)| filter.is_none_or(|f| n.contains(f)))
        .collect();
    if combos.is_empty() {
        return 0;
    }
    let screens = all_screens();
    let light_pal =
        ui_theme::ThemeController::new(ThemeSpec::Light, ui_theme::fonts::FontConfig::default())
            .palette()
            .clone();
    // D17: English catalog texts whose Vietnamese translation differs (so seeing them in the
    // Vietnamese UI means a hard-coded or untranslated label). Short tokens are skipped.
    let untranslated: Option<HashSet<String>> = (locale == Locale::Vi).then(|| {
        let en = i18n_catalog::Catalog::for_locale(Locale::En);
        let vi = i18n_catalog::Catalog::for_locale(Locale::Vi);
        let vi_values: HashSet<&str> = vi.iter().map(|(_, v)| v).collect();
        en.iter()
            .filter(|(k, v)| {
                v.chars().filter(|c| c.is_alphabetic()).count() >= 4
                    && !v.contains('{')
                    && vi.get(k).is_some_and(|tv| tv != *v)
                    && !vi_values.contains(v)
            })
            .map(|(_, v)| v.trim().to_owned())
            // Subtitle data (the fixture's style names) is not UI text.
            .filter(|v| v != "Default")
            .collect()
    });
    let footer: Vec<String> = {
        let cat = i18n_catalog::Catalog::for_locale(locale);
        [
            "btn-ok",
            "btn-cancel",
            "btn-apply",
            "btn-close",
            "btn-save",
            "btn-open",
            "btn-discard",
            "btn-yes",
            "btn-skip",
        ]
        .iter()
        .filter_map(|k| cat.get(k).map(str::to_owned))
        .collect()
    };
    let mut n = 0usize;
    for (combo, size, scale) in &combos {
        // A fresh shell + harness per combination: no state leaks between sizes / scales.
        let mut rig = make_rig(theme, locale, *size, *scale, opts.png);
        rig.harness.run_steps(2);
        let main_cap = settle_and_capture(&mut rig);
        if std::env::var_os("HLOUIS_W22_SWEEP_DEBUG").is_some() {
            eprintln!(
                "{combo}: content {:?} ppp {}",
                main_cap.screen,
                rig.harness.ctx.pixels_per_point()
            );
        }
        let main_layers: HashSet<LayerId> = main_cap.layers.iter().map(|l| l.id).collect();
        let grid_rect = rig.shell.borrow().last_pane_rects.grid;
        {
            let s = rig.shell.borrow();
            let pal = s.theme.palette();
            let icon = ui_theme::icon_atlas::IconColors::from_palette(pal);
            check_visuals(combo, &rig.harness.ctx, pal, &icon, findings);
            check_palette(combo, theme, pal, &light_pal, findings);
        }
        if combo.contains("-min-") {
            check_dialog_recentres(&mut rig, combo, *size, findings);
        }
        let main_icons = textured_meshes(&main_cap);
        let mut main_nodes: HashSet<(String, String, [i32; 4])> = HashSet::new();
        for screen in &screens {
            let name = screen.name();
            if !matches!(screen, Screen::Main) {
                close_everything(&mut rig);
                if !open_screen(&mut rig, screen) {
                    unreachable.insert(name.clone());
                    continue;
                }
            }
            let cap = if matches!(screen, Screen::Main) {
                main_cap.clone()
            } else {
                settle_and_capture(&mut rig)
            };
            n += 1;
            let new_layers: HashSet<LayerId> = cap
                .layers
                .iter()
                .map(|l| l.id)
                .filter(|id| !main_layers.contains(id))
                .collect();
            let (mut nodes, windows) = collect_nodes(&rig.harness);
            if matches!(screen, Screen::Main) {
                main_nodes = nodes.iter().map(node_key).collect();
            } else {
                // Main-window widgets still in the tree (under a menu popup) are not the popup's.
                nodes.retain(|n| n.window.is_some() || !main_nodes.contains(&node_key(n)));
            }
            let before = findings.list.len();
            let ctx = rig.harness.ctx.clone();
            let layer_at = move |p: Pos2| ctx.layer_id_at(p);
            let own_only = !matches!(screen, Screen::Main);
            check_screen(
                &ScreenCtx {
                    combo,
                    screen: &name,
                    new_layers: &new_layers,
                    own_only,
                    grid_rect,
                    footer: &footer,
                    popup_mode: false,
                    untranslated: untranslated.as_ref(),
                },
                &cap,
                &nodes,
                &windows,
                &layer_at,
                findings,
            );
            if matches!(screen, Screen::Menu(_)) {
                check_menu_reachable(&mut rig, combo, &name, &cap, &new_layers, &nodes, findings);
            }
            if let Some(dir) = opts.out_dir.as_ref().filter(|_| opts.png) {
                // Reference set: every screen of the working size at 100 % in English.
                if combo.ends_with("-EN-work-1") {
                    save_png(&mut rig, dir, &safe_name(&format!("ref_{combo}_{name}")));
                    png_state.count += 1;
                } else {
                    maybe_png(&mut rig, dir, combo, &name, findings, before, png_state);
                }
            }

            // Second step on the main window and dialogs: open the first combo box (main: the
            // style box of the edit area) and check the list's layer, clipping and position.
            if matches!(screen, Screen::Main | Screen::Prefs(_) | Screen::Dialog(_))
                && let Some(combo_rect) = nodes
                    .iter()
                    .find(|n| {
                        n.role == "ComboBox"
                            && !n.disabled
                            && n.window.is_some() == own_only
                            && cap.screen.contains(n.rect.center())
                    })
                    .map(|n| n.rect)
            {
                let before2 = findings.list.len();
                let base_layers: HashSet<LayerId> = cap.layers.iter().map(|l| l.id).collect();
                click_at(&rig.harness, combo_rect.center());
                let cap2 = settle_and_capture(&mut rig);
                let popup_layers: HashSet<LayerId> = cap2
                    .layers
                    .iter()
                    .map(|l| l.id)
                    .filter(|id| !base_layers.contains(id))
                    .collect();
                if !popup_layers.is_empty() {
                    let (nodes2, windows2) = collect_nodes(&rig.harness);
                    let ctx = rig.harness.ctx.clone();
                    let layer_at = move |p: Pos2| ctx.layer_id_at(p);
                    let name2 = format!("{name}+combo");
                    check_screen(
                        &ScreenCtx {
                            combo,
                            screen: &name2,
                            new_layers: &popup_layers,
                            own_only: true,
                            grid_rect: None,
                            footer: &[],
                            popup_mode: true,
                            untranslated: untranslated.as_ref(),
                        },
                        &cap2,
                        &nodes2,
                        &windows2,
                        &layer_at,
                        findings,
                    );
                    // The open list must be the top layer at its own centre.
                    for l in cap2.layers.iter().filter(|l| popup_layers.contains(&l.id)) {
                        if let Some(a) = l.area
                            && cap2.screen.contains(a.center())
                            && rig.harness.ctx.layer_id_at(a.center()) != Some(l.id)
                        {
                            findings.push(
                                combo,
                                &name2,
                                Check::LayerOrder,
                                "combo list does not get its clicks".to_owned(),
                                format!(
                                    "combo list {:?} at ({:.0},{:.0}): top layer there is {:?}",
                                    l.id.order,
                                    a.center().x,
                                    a.center().y,
                                    rig.harness.ctx.layer_id_at(a.center()).map(|x| x.order)
                                ),
                            );
                        }
                    }
                    if let Some(dir) = opts.out_dir.as_ref().filter(|_| opts.png) {
                        maybe_png(&mut rig, dir, combo, &name2, findings, before2, png_state);
                    }
                }
            }
            // D16: closing a dialog must leave the main window painted as before (icons).
            if matches!(screen, Screen::Prefs(_) | Screen::Dialog(_)) {
                close_everything(&mut rig);
                let after = settle_and_capture(&mut rig);
                let icons = textured_meshes(&after);
                if icons < main_icons {
                    findings.push(
                        combo,
                        &name,
                        Check::MainAfterDialog,
                        "fewer icons on the main window after closing".to_owned(),
                        format!(
                            "main window paints {icons} textured meshes (icons) after closing, {main_icons} before"
                        ),
                    );
                }
            }
        }
        close_everything(&mut rig);
    }
    n
}

fn count_textured(shape: &Shape) -> usize {
    match shape {
        Shape::Vec(v) => v.iter().map(count_textured).sum(),
        Shape::Mesh(m) => usize::from(m.texture_id != egui::TextureId::default()),
        Shape::Rect(r) => usize::from(r.brush.is_some()),
        _ => 0,
    }
}

/// Number of textured shapes (toolbar / menu icons) painted on screen.
fn textured_meshes(cap: &Capture) -> usize {
    cap.layers
        .iter()
        .flat_map(|l| l.shapes.iter())
        .map(|cs| count_textured(&cs.shape))
        .sum()
}

/// D15: a dialog opened in a small window must stay centred after the window is maximized.
fn check_dialog_recentres(rig: &mut Rig, combo: &str, size: [f32; 2], findings: &mut Findings) {
    close_everything(rig);
    rig.shell.borrow_mut().execute_command("app/options");
    let _ = settle_and_capture(rig);
    let big = SIZES[2].1;
    rig.harness.set_size(Vec2::new(big[0], big[1]));
    let cap = settle_and_capture(rig);
    let (_, windows) = collect_nodes(&rig.harness);
    if let Some((label, r)) = windows.first() {
        let sc = cap.screen;
        let dx = (r.center().x - sc.center().x).abs();
        let dy = (r.center().y - sc.center().y).abs();
        if dx > sc.width() * 0.1 || dy > sc.height() * 0.1 {
            findings.push(
                combo,
                "prefs:resize-to-max",
                Check::DialogPosition,
                format!("dialog \"{}\" not re-centred after maximize", short(label)),
                format!(
                    "dialog \"{}\" centre ({:.0},{:.0}) vs window centre ({:.0},{:.0}) after resizing {:.0}x{:.0} -> {:.0}x{:.0} lp",
                    short(label),
                    r.center().x,
                    r.center().y,
                    sc.center().x,
                    sc.center().y,
                    size[0],
                    size[1],
                    big[0],
                    big[1]
                ),
            );
        }
    }
    close_everything(rig);
    rig.harness.set_size(Vec2::new(size[0], size[1]));
    rig.harness.run_steps(3);
}

/// Palette-level state colours (D8-D12): selected rows, CPS warnings, secondary text on
/// selection, and Aqua Splash surfaces that must differ from Light.
#[allow(clippy::too_many_lines)]
fn check_palette(
    combo: &str,
    spec: ThemeSpec,
    pal: &theme::Palette,
    light: &theme::Palette,
    out: &mut Findings,
) {
    let c = ui_theme::rgba;
    let mut push = |check: Check, what: &str, fg: Color32, bg: Color32, need: f64| {
        let r = contrast(fg, bg);
        if r + 1e-6 < need {
            out.push(
                combo,
                "theme-palette",
                check,
                format!("{what} {} on {}", hex(fg), hex(bg)),
                format!("{what} {} on {} = {r:.2}:1 (< {need}:1)", hex(fg), hex(bg)),
            );
        }
    };
    let grid_bg = c(pal.grid_bg);
    push(
        Check::ThemeIdentity,
        "selected grid row vs normal row (state, 1.4.11)",
        c(pal.grid_selected_bg),
        grid_bg,
        3.0,
    );
    push(
        Check::ThemeIdentity,
        "active grid row vs normal row (state, 1.4.11)",
        c(pal.grid_active_bg),
        grid_bg,
        3.0,
    );
    push(
        Check::ThemeIdentity,
        "selection vs panel (state, 1.4.11)",
        c(pal.selection_bg),
        c(pal.panel_bg),
        3.0,
    );
    for (what, bg) in [
        ("grid", pal.grid_bg),
        ("grid zebra", pal.grid_zebra_bg),
        ("grid selected", pal.grid_selected_bg),
    ] {
        push(
            Check::TextContrast,
            &format!("CPS error text on {what}"),
            c(pal.grid_cps_error),
            c(bg),
            4.5,
        );
        push(
            Check::TextContrast,
            &format!("CPS warning text on {what}"),
            c(pal.grid_cps_warn),
            c(bg),
            4.5,
        );
    }
    push(
        Check::TextContrast,
        "secondary text on selection",
        c(pal.text_secondary),
        c(pal.selection_bg),
        4.5,
    );
    push(
        Check::TextContrast,
        "secondary text on selected grid row",
        c(pal.text_secondary),
        c(pal.grid_selected_bg),
        4.5,
    );
    push(
        Check::TextContrast,
        "secondary text on dialog",
        c(pal.text_secondary),
        c(pal.dialog_bg),
        4.5,
    );
    push(
        Check::TextContrast,
        "primary text on selected grid row",
        c(pal.text_primary),
        c(pal.grid_selected_bg),
        4.5,
    );
    if matches!(spec, ThemeSpec::AquaSplash) {
        for (what, a, b) in [
            ("window_bg", pal.window_bg, light.window_bg),
            ("panel_bg", pal.panel_bg, light.panel_bg),
            ("dialog_bg", pal.dialog_bg, light.dialog_bg),
            ("grid_bg", pal.grid_bg, light.grid_bg),
            ("menu_bg", pal.menu_bg, light.menu_bg),
            ("border", pal.border, light.border),
        ] {
            let near = [a.r.abs_diff(b.r), a.g.abs_diff(b.g), a.b.abs_diff(b.b)]
                .into_iter()
                .max()
                .unwrap_or(0)
                < 16;
            if near {
                out.push(
                    combo,
                    "theme-palette",
                    Check::ThemeIdentity,
                    format!("Aqua Splash {what} (near-)identical to Light"),
                    format!(
                        "Aqua Splash {what} {} vs Light {}: max channel difference < 16 (only accents recoloured, D11)",
                        hex(c(a)),
                        hex(c(b))
                    ),
                );
            }
        }
    }
}

fn maybe_png(
    rig: &mut Rig,
    dir: &Path,
    combo: &str,
    screen: &str,
    findings: &Findings,
    before: usize,
    png_state: &mut PngState,
) {
    // One picture per distinct (screen, check, key), first combination where it appears.
    let mut want = false;
    for f in &findings.list[before..] {
        if f.screen == screen
            && png_state
                .saved_keys
                .insert((f.screen.clone(), f.check, f.key.clone()))
        {
            want = true;
        }
    }
    if want && png_state.count < 25 {
        save_png(rig, dir, &safe_name(&format!("fail_{combo}_{screen}")));
        png_state.count += 1;
    }
}

// ---------------------------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------------------------

fn write_report(
    dir: &Path,
    findings: &Findings,
    screens: usize,
    secs: f64,
    unreachable: &BTreeSet<String>,
) {
    let _ = std::fs::create_dir_all(dir);
    let mut tsv = String::from("combo\tscreen\tcheck\tkey\tdetail\towner\n");
    for f in &findings.list {
        let _ = writeln!(
            tsv,
            "{}\t{}\t{}\t{}\t{}\t{}",
            f.combo,
            f.screen,
            f.check.name(),
            f.key.replace('\t', " "),
            f.detail.replace('\t', " "),
            f.check.owner()
        );
    }
    let _ = std::fs::write(dir.join("findings.tsv"), tsv);

    // Group the same finding across combinations.
    let mut groups: BTreeMap<(Check, String, String), Vec<&Finding>> = BTreeMap::new();
    for f in &findings.list {
        groups
            .entry((f.check, f.screen.clone(), f.key.clone()))
            .or_default()
            .push(f);
    }
    let mut by_check: BTreeMap<Check, (usize, usize)> = BTreeMap::new();
    for ((c, _, _), v) in &groups {
        let e = by_check.entry(*c).or_default();
        e.0 += 1;
        e.1 += v.len();
    }
    let mut md = String::new();
    let _ = writeln!(md, "# W22 sweep findings\n");
    let _ = writeln!(
        md,
        "Screens rendered: {screens}; distinct findings: {}; raw (per combination): {}; runtime {secs:.1} s.\n",
        groups.len(),
        findings.list.len()
    );
    let _ = writeln!(md, "| check | owner | distinct | raw |\n|---|---|---|---|");
    for (c, (d, r)) in &by_check {
        let _ = writeln!(md, "| {} | {} | {d} | {r} |", c.name(), c.owner());
    }
    if !unreachable.is_empty() {
        let _ = writeln!(
            md,
            "\nNot reachable headless: {}.",
            unreachable.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    let _ = writeln!(
        md,
        "\n| combo | screen | check | detail | likely owner |\n|---|---|---|---|---|"
    );
    let mut rows: Vec<_> = groups.iter().collect();
    rows.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(b.0)));
    for ((c, screen, _), v) in rows {
        let first = v[0];
        let combos = if v.len() == 1 {
            first.combo.clone()
        } else {
            format!("{} (+{} more)", first.combo, v.len() - 1)
        };
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {} |",
            combos,
            screen,
            c.name(),
            first.detail.replace('|', "\\|"),
            c.owner()
        );
    }
    let _ = std::fs::write(dir.join("FINDINGS.md"), md);
}

// ---------------------------------------------------------------------------------------------
// The test
// ---------------------------------------------------------------------------------------------

/// Results of the 8 passes (theme x language) run as parallel tests in this process; the pass
/// that finishes last writes the combined report.
struct Agg {
    findings: Vec<Finding>,
    screens: usize,
    done: usize,
    unreachable: BTreeSet<String>,
    started: Option<Instant>,
}

static AGG: std::sync::Mutex<Agg> = std::sync::Mutex::new(Agg {
    findings: Vec::new(),
    screens: 0,
    done: 0,
    unreachable: BTreeSet::new(),
    started: None,
});

const PASSES: usize = 8;

/// Serialises PNG (wgpu) passes, see `run_pass`.
static PNG_PASS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn run_pass(theme: (&str, ThemeSpec), lang: (&str, Locale)) {
    let t0 = Instant::now();
    if let Ok(mut agg) = AGG.lock()
        && agg.started.is_none()
    {
        agg.started = Some(t0);
    }
    let strict = std::env::var("HLOUIS_W22_SWEEP_STRICT").is_ok_and(|v| v == "1");
    let out_dir = std::env::var_os("HLOUIS_W22_SWEEP_OUT").map(PathBuf::from);
    let filter = std::env::var("HLOUIS_W22_SWEEP_FILTER").ok();
    if let Some(d) = &out_dir {
        let _ = std::fs::create_dir_all(d);
    }
    let png = std::env::var("HLOUIS_W22_SWEEP_PNG").is_ok_and(|v| v == "1") && out_dir.is_some();
    // wgpu device creation / teardown from several test threads at once crashes the process
    // (STATUS_ACCESS_VIOLATION on Windows), so PNG passes run one at a time. The default
    // (no PNG) passes stay parallel.
    let _png_guard = png.then(|| {
        PNG_PASS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let opts = RunOpts { out_dir, png };
    let mut findings = Findings::default();
    let mut png_state = PngState {
        saved_keys: HashSet::new(),
        count: 0,
    };
    let mut unreachable = BTreeSet::new();
    let screens = run_theme_lang(
        theme.0,
        theme.1,
        lang.0,
        lang.1,
        filter.as_deref(),
        &opts,
        &mut findings,
        &mut png_state,
        &mut unreachable,
    );
    let secs = t0.elapsed().as_secs_f64();
    eprintln!(
        "W22 sweep {}-{}: {screens} screens, {} findings, {secs:.1} s",
        theme.0,
        lang.0,
        findings.list.len()
    );

    let report = gate(&findings, strict, theme.0, lang.0);

    if let Ok(mut agg) = AGG.lock() {
        agg.findings.extend(findings.list.iter().cloned());
        agg.screens += screens;
        agg.unreachable.extend(unreachable);
        agg.done += 1;
        if agg.done == PASSES {
            let wall = agg.started.map_or(secs, |t| t.elapsed().as_secs_f64());
            eprintln!(
                "W22 sweep total: {} screens, {} findings, {wall:.1} s wall",
                agg.screens,
                agg.findings.len()
            );
            if let Some(d) = &opts.out_dir {
                let all = Findings {
                    list: agg.findings.clone(),
                    seen_in_combo: HashSet::new(),
                };
                write_report(d, &all, agg.screens, wall, &agg.unreachable);
            }
        }
    }

    assert!(
        report.is_empty(),
        "W22 sweep findings ({}):\n{report}",
        if strict {
            "strict"
        } else {
            "not known on main"
        }
    );
}

/// Splits a pass's findings: pairs in `MAIN_KNOWN` are summarised on stderr (unless `strict`),
/// every other finding is returned as the failure report.
fn gate(findings: &Findings, strict: bool, theme: &str, lang: &str) -> String {
    let known: HashSet<(&str, String)> = MAIN_KNOWN
        .iter()
        .map(|(c, s)| (*c, (*s).to_owned()))
        .collect();
    let mut report = String::new();
    // Known findings (pairs in MAIN_KNOWN) are reported, not failed, in the default mode:
    // one line per (check, screen) with its count, so CI logs show what is still open.
    let mut known_hits: BTreeMap<(&str, String), usize> = BTreeMap::new();
    for f in &findings.list {
        // Screens are grouped without the combo suffix ("prefs:General+combo" -> "prefs:General").
        let base = f.screen.split('+').next().unwrap_or(&f.screen).to_owned();
        let is_known = known.contains(&(f.check.name(), base.clone()));
        if is_known {
            *known_hits.entry((f.check.name(), base)).or_default() += 1;
        }
        if strict || !is_known {
            let _ = writeln!(
                report,
                "{} | {} | {} | {}",
                f.combo,
                f.screen,
                f.check.name(),
                f.detail
            );
        }
    }

    if !known_hits.is_empty() {
        let mut lines = String::new();
        for ((check, screen), n) in &known_hits {
            let _ = writeln!(lines, "  {check} | {screen} | {n}");
        }
        eprintln!(
            "W22 sweep {}-{}: known on main (reported{}; check | screen | findings):\n{lines}",
            theme,
            lang,
            if strict {
                ", strict fails on them"
            } else {
                ", not failed"
            }
        );
    }

    report
}

const EN: (&str, Locale) = LANGS[0];
const VI: (&str, Locale) = LANGS[1];

#[test]
fn w22_sweep_light_en() {
    run_pass(THEMES[0], EN);
}
#[test]
fn w22_sweep_light_vi() {
    run_pass(THEMES[0], VI);
}
#[test]
fn w22_sweep_dark_en() {
    run_pass(THEMES[1], EN);
}
#[test]
fn w22_sweep_dark_vi() {
    run_pass(THEMES[1], VI);
}
#[test]
fn w22_sweep_aqua_en() {
    run_pass(THEMES[2], EN);
}
#[test]
fn w22_sweep_aqua_vi() {
    run_pass(THEMES[2], VI);
}
#[test]
fn w22_sweep_aqua_eye_comfort_100_en() {
    run_pass(EYE_AQUA, EN);
}
#[test]
fn w22_sweep_aqua_eye_comfort_100_vi() {
    run_pass(EYE_AQUA, VI);
}

/// `MAIN_KNOWN` must name real checks, be sorted and have no duplicates, so a typo cannot hide
/// a finding and a removed pair is easy to review.
#[test]
fn w22_sweep_main_known_is_valid() {
    let checks = [
        Check::TextClipped,
        Check::TextOverlap,
        Check::OutsideWindow,
        Check::MenuUnreachable,
        Check::TextContrast,
        Check::ControlContrast,
        Check::LayerOrder,
        Check::ThemeIdentity,
        Check::DialogPosition,
        Check::MainAfterDialog,
        Check::Untranslated,
    ];
    let names: HashSet<&str> = checks.iter().map(|c| c.name()).collect();
    for (check, screen) in MAIN_KNOWN {
        assert!(
            names.contains(check),
            "unknown check {check:?} in MAIN_KNOWN"
        );
        assert!(
            !screen.is_empty() && !screen.contains('+'),
            "bad screen {screen:?}"
        );
    }
    assert!(
        MAIN_KNOWN.windows(2).all(|w| w[0] < w[1]),
        "MAIN_KNOWN must be sorted without duplicates"
    );
}
