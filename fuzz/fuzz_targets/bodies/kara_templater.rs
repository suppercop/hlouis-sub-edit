use ass_core::parse_ass_bytes;
use kara_templater::{EngineConfig, KaraTemplater, strip_fx_lines};
use karaskel::{TextExtents, TextMetric};
use std::collections::HashMap;
use std::time::Duration;

struct FuzzExtents;

impl TextExtents for FuzzExtents {
    fn extents(&self, _style: &ass_core::AssStyle, text: &str) -> TextMetric {
        #[allow(clippy::cast_precision_loss)]
        let width = (text.len() as f64) * 10.0;
        TextMetric {
            width,
            height: 24.0,
            descent: 4.0,
            ext_lead: 0.0,
        }
    }
}

pub fn run(data: &[u8]) {
    let (parsed, _) = parse_ass_bytes(data);
    let mut script = parsed.value;
    let _ = strip_fx_lines(&mut script);

    let cfg = EngineConfig {
        memory_limit_bytes: 4 * 1024 * 1024,
        max_instructions: 25_000,
        timeout: Duration::from_millis(25),
        abort_on_lint_errors: false,
        generate_furigana: true,
        video: None,
        font_bytes: HashMap::new(),
        font_loader: None,
        ..EngineConfig::default()
    };
    let engine = KaraTemplater::new(cfg);
    if engine.apply(&mut script, &FuzzExtents).is_ok() {
        for ev in script.events() {
            assert!(std::str::from_utf8(ev.text().as_bytes()).is_ok());
        }
    }
}
