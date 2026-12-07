//! Deterministic fuzz smoke test running on stable Rust.
//!
//! Exercises all 15 parser fuzz entrypoints across generated seeds plus 500 PRNG-mutated
//! byte streams per target (7,500+ total fuzz executions) to verify zero panics.

use std::fs;
use std::path::PathBuf;

#[path = "../fuzz_targets/bodies/ass_tools.rs"]
mod body_ass_tools;
#[path = "../fuzz_targets/bodies/automation4.rs"]
mod body_automation4;
#[path = "../fuzz_targets/bodies/edit_box_ops.rs"]
mod body_edit_box_ops;
#[path = "../fuzz_targets/bodies/edit_ops.rs"]
mod body_edit_ops;
#[path = "../fuzz_targets/bodies/hlouis_tools.rs"]
mod body_hlouis_tools;
#[path = "../fuzz_targets/bodies/kara_templater.rs"]
mod body_kara_templater;
#[path = "../fuzz_targets/bodies/mkv_import.rs"]
mod body_mkv_import;
#[path = "../fuzz_targets/bodies/visual_tools_extra.rs"]
mod body_visual_tools_extra;

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        let mut buf = seed.to_vec();
        if buf.is_empty() {
            let len = usize::try_from(self.next_u64() % 64).unwrap_or(0);
            buf.resize(len, 0);
        }
        let ops = 1 + usize::try_from(self.next_u64() % 6).unwrap_or(0);
        for _ in 0..ops {
            match self.next_u64() % 4 {
                0 if !buf.is_empty() => {
                    let idx = usize::try_from(self.next_u64()).unwrap_or(0) % buf.len();
                    buf[idx] ^= u8::try_from(self.next_u64() & 0xFF).unwrap_or(0xFF);
                }
                1 if buf.len() < 4096 => {
                    let idx = usize::try_from(self.next_u64()).unwrap_or(0) % (buf.len() + 1);
                    let byte = u8::try_from(self.next_u64() & 0xFF).unwrap_or(0);
                    buf.insert(idx, byte);
                }
                2 if !buf.is_empty() => {
                    let idx = usize::try_from(self.next_u64()).unwrap_or(0) % buf.len();
                    buf.remove(idx);
                }
                _ => {
                    let keep = usize::try_from(self.next_u64()).unwrap_or(0) % (buf.len() + 1);
                    buf.truncate(keep);
                }
            }
        }
        buf
    }
}

fn load_seeds(target: &str) -> Vec<Vec<u8>> {
    let dir = PathBuf::from(env!("OUT_DIR")).join("seeds").join(target);
    let mut seeds = vec![Vec::new()];
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(bytes) = fs::read(e.path()) {
                seeds.push(bytes);
            }
        }
    }
    seeds
}

fn run_target(name: &str, f: fn(&[u8]), rng: &mut XorShift64) {
    let seeds = load_seeds(name);
    for seed in &seeds {
        f(seed);
    }
    for i in 0..500usize {
        let base = &seeds[i % seeds.len()];
        let mutated = rng.mutate(base);
        f(&mutated);
    }
}

fn run_target_with_extra_seeds(
    name: &str,
    extra_seeds: &[&[u8]],
    f: fn(&[u8]),
    rng: &mut XorShift64,
) {
    let mut seeds = load_seeds(name);
    for s in extra_seeds {
        seeds.push((*s).to_vec());
    }
    for seed in &seeds {
        f(seed);
    }
    for i in 0..500usize {
        let base = &seeds[i % seeds.len()];
        let mutated = rng.mutate(base);
        f(&mutated);
    }
}

#[test]
fn smoke_fuzz_all_eleven_parsers_zero_panics() {
    let mut rng = XorShift64(0x5EED_CAFE_BABE_1337);
    run_target("fuzz_ass_core", hlouis_fuzz::fuzz_ass_core, &mut rng);
    run_target("fuzz_mkv_subs", hlouis_fuzz::fuzz_mkv_subs, &mut rng);
    run_target("fuzz_keyframes", hlouis_fuzz::fuzz_keyframes, &mut rng);
    run_target(
        "fuzz_aegisub_config",
        hlouis_fuzz::fuzz_aegisub_config,
        &mut rng,
    );
    run_target("fuzz_settings", hlouis_fuzz::fuzz_settings, &mut rng);
    run_target("fuzz_project", hlouis_fuzz::fuzz_project, &mut rng);
    run_target(
        "fuzz_styles_catalog",
        hlouis_fuzz::fuzz_styles_catalog,
        &mut rng,
    );
    run_target("fuzz_karaskel", hlouis_fuzz::fuzz_karaskel, &mut rng);
    run_target(
        "fuzz_syntax_highlight",
        hlouis_fuzz::fuzz_syntax_highlight,
        &mut rng,
    );
    run_target(
        "fuzz_visual_tools",
        hlouis_fuzz::fuzz_visual_tools,
        &mut rng,
    );
    let ae_motion_seed: &[u8] = b"Adobe After Effects 8.0 Keyframe Data\n\tUnits Per Second\t23.976\n\tSource Width\t1920\n\tSource Height\t1080\nTransform\tPosition\n\tFrame\tX pixels\tY pixels\tZ pixels\n\t0\t960\t540\t0\n\t10\t1000\t560\t0\nEnd of Keyframe Data\n";
    run_target_with_extra_seeds(
        "fuzz_visual_tools",
        &[ae_motion_seed],
        body_visual_tools_extra::run,
        &mut rng,
    );
    run_target(
        "fuzz_template_doctor",
        hlouis_fuzz::fuzz_template_doctor,
        &mut rng,
    );
    run_target(
        "fuzz_subtitle_formats",
        hlouis_fuzz::fuzz_subtitle_formats,
        &mut rng,
    );
    run_target("fuzz_spellcheck", hlouis_fuzz::fuzz_spellcheck, &mut rng);
    run_target(
        "fuzz_perf_metrics",
        hlouis_fuzz::fuzz_perf_metrics,
        &mut rng,
    );
    run_target(
        "fuzz_dialogs_model",
        hlouis_fuzz::fuzz_dialogs_model,
        &mut rng,
    );

    let ass_seed: &[u8] = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{=1}{\\pos(100,200)\\k50}Xin {\\b1}chao{\\b0}\nDialogue: 0,0:00:03.00,0:00:05.00,Default,,0,0,0,,Second line\n";
    let kara_seed: &[u8] = b"[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nComment: 0,0:00:00.00,0:00:00.00,Default,,0,0,0,template syl,{\\pos($x,$y)}$syl\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,karaoke,{\\k50}ka{\\k50}ra\n";
    let srt_seed: &[u8] = b"<b>Hello</b> <i>world</i>\nLine 2";
    run_target_with_extra_seeds("fuzz_ass_core", &[ass_seed], body_ass_tools::run, &mut rng);
    run_target_with_extra_seeds("fuzz_ass_core", &[ass_seed], body_edit_ops::run, &mut rng);
    run_target_with_extra_seeds(
        "fuzz_syntax_highlight",
        &[ass_seed, br"{\b1}Xin chao"],
        body_edit_box_ops::run,
        &mut rng,
    );
    run_target_with_extra_seeds(
        "fuzz_ass_core",
        &[ass_seed, br"{=1}{\b1}{\b0}Hello  world"],
        body_hlouis_tools::run,
        &mut rng,
    );
    run_target_with_extra_seeds("fuzz_mkv_subs", &[srt_seed], body_mkv_import::run, &mut rng);
    run_target_with_extra_seeds(
        "fuzz_karaskel",
        &[kara_seed],
        body_kara_templater::run,
        &mut rng,
    );
    let lua_seed: &[u8] = br#"script_name="Seed"
local re = require("aegisub.re")
local function p(subs, sel) re.find("hello", "[a-z]+") end
aegisub.register_macro("Seed/Run", "", p)"#;
    run_target_with_extra_seeds(
        "fuzz_automation4",
        &[lua_seed],
        body_automation4::run,
        &mut rng,
    );
}
