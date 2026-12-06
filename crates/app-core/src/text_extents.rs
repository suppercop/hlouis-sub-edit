use ass_core::{AssStyle, ScriptFile};
use karaskel::{FontFaceMetrics, FontTextExtents, TextExtents, TextMetric};
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::OnceLock;

static DEFAULT_FONT_DEFS: OnceLock<egui::FontDefinitions> = OnceLock::new();

/// Application [`TextExtents`] provider.
///
/// Uses bundled TrueType faces (`Ubuntu-Light`, `Hack`) when explicitly registered, real Windows
/// GDI `GetTextExtentPoint32W` / `GetTextMetricsW` (at `fontsize * 64` cell height) on Windows
/// for system fonts to match Aegisub 3.5.1, and TrueType/OpenType parsing on non-Windows.
pub struct AppTextExtents {
    ttf: FontTextExtents,
    #[cfg(windows)]
    gdi: Option<fonts_dwrite::gdi_extents::GdiTextExtents>,
}

impl AppTextExtents {
    /// Looks up an explicitly registered TrueType/OpenType face (e.g. bundled `Ubuntu-Light`).
    #[must_use]
    pub fn face_for(&self, family_name: &str) -> Option<&FontFaceMetrics> {
        self.ttf.face_for(family_name)
    }
}

impl TextExtents for AppTextExtents {
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
        if let Some(face) = self.ttf.face_for(style.fontname()) {
            return face.measure(style, text);
        }
        #[cfg(windows)]
        if let Some(gdi) = &self.gdi
            && let Some((raw_w, raw_h, raw_descent, raw_ext_lead)) = gdi.measure_raw(
                style.fontname(),
                style.fontsize(),
                style.bold(),
                style.italic() != 0,
                text,
            )
        {
            let scale_x = style.scale_x() / 100.0;
            let scale_y = style.scale_y() / 100.0;
            let n = text.chars().count() as f64;
            return TextMetric {
                width: (raw_w + n * style.spacing()) * scale_x,
                height: raw_h * scale_y,
                descent: raw_descent * scale_y,
                ext_lead: raw_ext_lead * scale_y,
            };
        }
        self.ttf.extents(style, text)
    }
}

/// Builds the app's [`AppTextExtents`] provider for `script`, registering egui's bundled fonts
/// (`Ubuntu-Light`, `Hack`) plus Windows GDI on Windows or system font files on non-Windows.
#[must_use]
pub fn app_text_extents(script: &ScriptFile) -> AppTextExtents {
    let mut ttf = FontTextExtents::new();
    let defs = DEFAULT_FONT_DEFS.get_or_init(egui::FontDefinitions::default);
    for (name, data) in &defs.font_data {
        let _ = ttf.register_bytes(name, (*data.font).as_ref());
        if name == "Hack" {
            let _ = ttf.register_bytes("Hack-Regular", (*data.font).as_ref());
        }
    }

    #[cfg(not(windows))]
    {
        let mut search_dirs: Vec<PathBuf> = Vec::new();
        if let Some(windir) = std::env::var_os("WINDIR") {
            search_dirs.push(PathBuf::from(windir).join("Fonts"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            search_dirs.push(
                PathBuf::from(local)
                    .join("Microsoft")
                    .join("Windows")
                    .join("Fonts"),
            );
        }
        search_dirs.push(PathBuf::from("/usr/share/fonts"));

        for style in script.styles() {
            let fam = style.fontname().trim().trim_start_matches('@');
            if fam.is_empty() || ttf.face_for(fam).is_some() {
                continue;
            }
            let candidates: &[&str] = match fam.to_ascii_lowercase().as_str() {
                "arial" => &["arial.ttf", "Arial.ttf"],
                "segoe ui" => &["segoeui.ttf", "SegoeUI.ttf"],
                "times new roman" => &["times.ttf", "Times.ttf"],
                "calibri" => &["calibri.ttf"],
                "consolas" => &["consola.ttf"],
                "tahoma" => &["tahoma.ttf"],
                "verdana" => &["verdana.ttf"],
                "trebuchet ms" => &["trebuc.ttf"],
                _ => &[],
            };
            'search: for dir in &search_dirs {
                for file in candidates {
                    let p = dir.join(file);
                    if p.is_file() && ttf.register_file(fam, &p) {
                        break 'search;
                    }
                }
                let truetype_path = dir.join(format!("{fam}.ttf"));
                if truetype_path.is_file() && ttf.register_file(fam, &truetype_path) {
                    break 'search;
                }
                let opentype_path = dir.join(format!("{fam}.otf"));
                if opentype_path.is_file() && ttf.register_file(fam, &opentype_path) {
                    break 'search;
                }
            }
        }
    }
    #[cfg(windows)]
    let _ = script;

    AppTextExtents {
        ttf,
        #[cfg(windows)]
        gdi: fonts_dwrite::gdi_extents::GdiTextExtents::new(),
    }
}
