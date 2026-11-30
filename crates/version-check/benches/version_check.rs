use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use std::time::Duration;
use version_check::{DEFAULT_TIMEOUT, ReleaseTransport, SemVer, UpdateError, check_for_updates};

struct StaticTransport(&'static str);

impl ReleaseTransport for StaticTransport {
    fn fetch_latest_json(&self, _url: &str, _timeout: Duration) -> Result<String, UpdateError> {
        Ok(self.0.to_owned())
    }
}

fn bench_version_check(c: &mut Criterion) {
    c.bench_function("version_check_semver_parse", |b| {
        b.iter(|| black_box(SemVer::parse(black_box("v1.23.45-rc.1"))));
    });

    // Added benchmark (fresh state, after existing bench).
    let transport = StaticTransport(
        r#"{"tag_name":"v0.3.0","name":"0.3.0","html_url":"https://github.com/suppercop/hlouis-sub-edit/releases/tag/v0.3.0","body":"notes","published_at":"2026-11-27T12:00:00Z"}"#,
    );
    let current = SemVer {
        major: 0,
        minor: 2,
        patch: 0,
    };
    c.bench_function("version_check_parse_release_json", |b| {
        b.iter(|| {
            black_box(check_for_updates(
                black_box(current),
                true,
                DEFAULT_TIMEOUT,
                &transport,
            ))
        });
    });
}

criterion_group!(benches, bench_version_check);
criterion_main!(benches);
