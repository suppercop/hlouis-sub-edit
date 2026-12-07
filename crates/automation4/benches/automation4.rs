use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ass_core::{AssEvent, AssTime, ScriptFile};
use automation4::{AutomationHost, AutomationSandboxPolicy, MacroRunContext, MacroStep, SubsState};
use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use tempfile::TempDir;

fn build_10k_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let ev_sec = script.ensure_events_section_mut();
    for i in 0..10_000u32 {
        let start = AssTime::from_cs(i * 100);
        let end = AssTime::from_cs(i * 100 + 90);
        ev_sec.push_event(AssEvent::dialogue(start, end, format!("Dialogue line {i}")));
    }
    script
}

fn bench_automation4(c: &mut Criterion) {
    let script = build_10k_script();

    c.bench_function("automation4_subs_10k_roundtrip", |b| {
        b.iter(|| {
            let state = SubsState::from_script(black_box(&script));
            assert_eq!(state.len(), state.event_offset() + 10_000);
            let out = state.into_script();
            black_box(out);
        });
    });

    let dir = TempDir::new().expect("tempdir");
    let script_path = dir.path().join("bench_shift.lua");
    fs::write(
        &script_path,
        r#"
script_name = "Bench Shift"
local function run(subs, sel)
    for i = 1, #subs do
        local l = subs[i]
        if l.class == "dialogue" then
            l.start_time = l.start_time + 10
            l.end_time = l.end_time + 10
            subs[i] = l
        end
    end
end
aegisub.register_macro("Bench/Shift", "Shift all", run)
"#,
    )
    .expect("write bench script");

    let mut host = AutomationHost::new(
        AutomationSandboxPolicy {
            max_wall_time: Duration::from_secs(30),
            ..AutomationSandboxPolicy::default()
        },
        false,
    );
    host.set_isolated_dirs(Vec::new(), Vec::new(), vec![script_path]);
    host.reload_all().expect("reload");
    let macro_id = host.macros()[0].macro_id.clone();

    c.bench_function("automation4_lua_macro_10k_lines", |b| {
        b.iter(|| {
            let session = host
                .start_macro(
                    &macro_id,
                    black_box(&script),
                    &[0],
                    Some(0),
                    MacroRunContext {
                        cancel_flag: Some(Arc::new(AtomicBool::new(false))),
                        ..MacroRunContext::default()
                    },
                )
                .expect("start_macro");
            let (_, step) = session.step_initial().expect("run");
            match step {
                MacroStep::Finished(out) => black_box(out),
                other => panic!("unexpected macro step: {other:?}"),
            }
        });
    });

    let mut script_20k = ScriptFile::new_default();
    {
        let ev_sec = script_20k.ensure_events_section_mut();
        for i in 0..20_000u32 {
            let start = AssTime::from_cs(i * 100);
            let end = AssTime::from_cs(i * 100 + 90);
            ev_sec.push_event(AssEvent::dialogue(start, end, format!("Dialogue {i}")));
        }
    }
    let val_path = dir.path().join("bench_val.lua");
    fs::write(
        &val_path,
        r#"
script_name = "Bench Val"
local function run(subs, sel) end
local function val(subs, sel) return #sel > 0 end
aegisub.register_macro("Bench/Validate", "Val", run, val)
"#,
    )
    .expect("write bench val");
    let mut val_host = AutomationHost::new(AutomationSandboxPolicy::default(), false);
    val_host.set_isolated_dirs(Vec::new(), Vec::new(), vec![val_path]);
    val_host.reload_all().expect("reload val");

    c.bench_function("automation4_validate_menu_20k_lines", |b| {
        b.iter(|| {
            let res = val_host.validate_all_macros(black_box(&script_20k), &[0], Some(0));
            black_box(res);
        });
    });
}

criterion_group!(benches, bench_automation4);
criterion_main!(benches);
