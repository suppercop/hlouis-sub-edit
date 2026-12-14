//! Regenerates `crates/theme/src/palette_table.bin`: every palette (3 base themes + 3 x 101 Eye
//! Comfort strengths) computed by the full CIELAB pipeline, 64 RGBA tokens each in
//! [`theme::Palette::all_tokens`] order. Run after any palette-pipeline change:
//! `cargo run -p theme --example gen_palette_table` (the `w22_palette_table_*` test fails until
//! the table matches the pipeline).

use theme::{BaseTheme, ThemeSpec};

fn main() {
    let mut specs = vec![ThemeSpec::Light, ThemeSpec::Dark, ThemeSpec::AquaSplash];
    for base in [BaseTheme::Light, BaseTheme::Dark, BaseTheme::AquaSplash] {
        for strength in 0..=100u8 {
            specs.push(ThemeSpec::EyeComfort { base, strength });
        }
    }
    let mut out = Vec::with_capacity(specs.len() * 64 * 4);
    for spec in specs {
        for (_, c) in theme::palette_computed(spec).all_tokens() {
            out.extend_from_slice(&[c.r, c.g, c.b, c.a]);
        }
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/palette_table.bin");
    std::fs::write(&path, &out).expect("write palette table");
    println!("wrote {} bytes to {}", out.len(), path.display());
}
