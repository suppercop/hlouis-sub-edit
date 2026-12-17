//! Additional media declared in the main ASS project. Questions are snapshots: never
//! resolve a different set of files from a mutated document when the user clicks Yes.
use crate::{EditorApp, LinkedFilesMode, transport};
use project::keys;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Sidecars {
    audio: Option<PathBuf>,
    timecodes: Option<PathBuf>,
    keyframes: Option<PathBuf>,
    external_audio: bool,
}

fn available(sub: &Path, path: &Path) -> bool {
    if project::is_remote_or_device_path(path) && !project::shares_same_unc_root(sub, path) {
        return false;
    }
    let Ok(meta) = path.metadata() else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // OFFLINE, RECALL_ON_OPEN, RECALL_ON_DATA_ACCESS: no background hydration.
        if meta.file_attributes() & (0x1000 | 0x0004_0000 | 0x0040_0000) != 0 {
            return false;
        }
    }
    meta.is_file()
}

impl EditorApp {
    pub(super) fn has_link_prompt(&self) -> bool {
        self.pending_remembered_video.is_some()
            || self.transport.pending_sidecars.audio.is_some()
            || self.transport.pending_sidecars.timecodes.is_some()
            || self.transport.pending_sidecars.keyframes.is_some()
    }

    fn localized_link_label<'a>(&'a self, key: &'a str) -> &'a str {
        match key {
            keys::VIDEO_FILE => self.shell.catalog.get("link-label-video").unwrap_or(key),
            keys::AUDIO_FILE => self.shell.catalog.get("link-label-audio").unwrap_or(key),
            keys::TIMECODES_FILE => self
                .shell
                .catalog
                .get("link-label-timecodes")
                .unwrap_or(key),
            keys::KEYFRAMES_FILE => self
                .shell
                .catalog
                .get("link-label-keyframes")
                .unwrap_or(key),
            _ => key,
        }
    }

    pub(super) fn link_prompt_paths(&self) -> String {
        let extras = &self.transport.pending_sidecars;
        [
            (keys::VIDEO_FILE, &self.pending_remembered_video),
            (keys::AUDIO_FILE, &extras.audio),
            (keys::TIMECODES_FILE, &extras.timecodes),
            (keys::KEYFRAMES_FILE, &extras.keyframes),
        ]
        .into_iter()
        .filter_map(|(key, p)| {
            p.as_ref()
                .map(|p| format!("{}: {}", self.localized_link_label(key), p.display()))
        })
        .collect::<Vec<_>>()
        .join("\n")
    }

    /// Resolve project links relative to the script. A matching video does not imply
    /// the same external audio, timecodes or keyframes.
    pub fn check_remembered_video_for_subtitle(&mut self, sub_path: &Path) {
        self.pending_remembered_video = None;
        self.transport.pending_sidecars = Sidecars::default();
        let mode = self.shell.settings.general.autoload_linked_files;
        if mode == LinkedFilesMode::Never {
            return;
        }
        let (links, warnings) = project::read_project_links_with_warnings(self.shell.doc.script());
        for w in warnings {
            let msg = self.fmt_msg(
                "status-project-metadata-warning",
                &[("warning", &w)],
                &format!("Project metadata: {w}"),
            );
            self.notify_status(msg);
        }
        let (candidate, skipped, declared) = self.linked_video_candidate(sub_path, &links);
        let mut errors = Vec::new();
        if let Some(p) = skipped {
            let path_s = p.display().to_string();
            let msg = self.fmt_msg(
                "log-skipped-remote-linked-video",
                &[("path", &path_s)],
                &format!("Skipped remote linked video outside subtitle root: {path_s}"),
            );
            self.notify_log_only(msg);
        }
        if links.video_file.is_some()
            && let Some(path) = &declared
            && candidate.as_ref() != Some(path)
        {
            errors.push(format!(
                "{}: {}",
                self.localized_link_label(keys::VIDEO_FILE),
                path.display()
            ));
        }
        let video = candidate.filter(|p| self.video_path.as_ref() != Some(p));
        let script = std::path::absolute(sub_path).ok();
        let base = script
            .as_deref()
            .unwrap_or(sub_path)
            .parent()
            .unwrap_or(Path::new(""));
        let mut resolve = |label: &str, raw: Option<&str>| {
            let raw = raw?.trim();
            if raw.is_empty() || project::is_aegisub_marker(raw) {
                return None;
            }
            let path = PathBuf::from(project::resolve_project_path(&base.to_string_lossy(), raw));
            if (label == keys::AUDIO_FILE
                && !transport::is_audio_path(&path)
                && !transport::is_video_path(&path))
                || !path.is_absolute()
                || !available(sub_path, &path)
            {
                let disp_label = match label {
                    keys::VIDEO_FILE => self.shell.catalog.get("link-label-video").unwrap_or(label),
                    keys::AUDIO_FILE => self.shell.catalog.get("link-label-audio").unwrap_or(label),
                    keys::TIMECODES_FILE => self
                        .shell
                        .catalog
                        .get("link-label-timecodes")
                        .unwrap_or(label),
                    keys::KEYFRAMES_FILE => self
                        .shell
                        .catalog
                        .get("link-label-keyframes")
                        .unwrap_or(label),
                    _ => label,
                };
                errors.push(format!("{disp_label}: {}", path.display()));
                return None;
            }
            Some(path)
        };
        let audio = resolve(keys::AUDIO_FILE, links.audio_file.as_deref());
        let external_audio = links
            .audio_file
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty() && !project::is_aegisub_marker(v));
        self.transport.pending_sidecars = Sidecars {
            audio: audio.filter(|p| self.audio_path.as_ref() != Some(p)),
            timecodes: resolve(keys::TIMECODES_FILE, links.timecodes_file.as_deref())
                .filter(|p| video.is_some() || self.shell.timecodes_path.as_ref() != Some(p)),
            keyframes: resolve(keys::KEYFRAMES_FILE, links.keyframes_file.as_deref())
                .filter(|p| video.is_some() || self.shell.keyframes_path.as_ref() != Some(p)),
            external_audio,
        };
        self.pending_remembered_video = video;
        if mode == LinkedFilesMode::Always
            && (self.pending_remembered_video.is_none() || self.factory.is_some())
        {
            let ctx = self.wake_ctx.clone().unwrap_or_default();
            self.open_pending_links(&ctx, &mut errors);
        }
        self.report_link_errors(&errors);
    }

    pub(super) fn report_link_errors(&mut self, errors: &[String]) {
        if !errors.is_empty() {
            let heading = self
                .shell
                .catalog
                .get("err-project-links")
                .unwrap_or("Could not open these linked files:");
            self.notify_error(format!("{heading}\n{}", errors.join("\n")));
        }
    }

    pub(super) fn open_pending_links(&mut self, ctx: &egui::Context, errors: &mut Vec<String>) {
        let extra = std::mem::take(&mut self.transport.pending_sidecars);
        if let Some(video) = self.pending_remembered_video.take() {
            let use_embedded = !extra.external_audio
                && (self.audio.is_none() || self.audio_path == self.video_path);
            if let Err(e) = self.open_video_with_audio(&video, ctx, use_embedded) {
                errors.push(format!("{}: {e}", video.display()));
                return;
            }
        }
        // open_video detaches the old timeline synchronously. Install overrides now:
        // both initial and refined metadata give these paths precedence over decoder data.
        if let Some(path) = extra.audio
            && let Err(e) = self.open_audio(&path, ctx)
        {
            errors.push(format!("{}: {e}", path.display()));
        }
        if let Some(path) = extra.timecodes
            && let Err(e) = self.load_aux_timecodes_file(&path)
        {
            errors.push(format!("{}: {e}", path.display()));
        }
        if let Some(path) = extra.keyframes
            && let Err(e) = self.load_aux_keyframes_file(&path)
        {
            errors.push(format!("{}: {e}", path.display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_inputs_follow_policy_and_keep_undeclared_media() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(root);
        app.shell.settings.audio.smart_timing = false;
        let wav = root.join("voice.wav");
        let mut w = hound::WavWriter::create(
            &wav,
            hound::WavSpec {
                channels: 1,
                sample_rate: 16000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        w.write_sample(0i16).unwrap();
        w.finalize().unwrap();
        std::fs::write(root.join("kf.txt"), "# keyframe format v1\nfps 25\n0\n2\n").unwrap();
        for (name, delta) in [("a", 40), ("b", 50)] {
            std::fs::write(
                root.join(format!("{name}.txt")),
                format!(
                    "# timestamp format v2\n0\n{delta}\n{}\n{}\n",
                    delta * 2,
                    delta * 3
                ),
            )
            .unwrap();
        }
        let open = |app: &mut EditorApp, mode, links: &str| {
            let path = root.join("test.ass");
            std::fs::write(
                &path,
                format!(
                    "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\n{links}\n"
                ),
            )
            .unwrap();
            app.shell.settings.general.autoload_linked_files = mode;
            app.open_file(&path).unwrap();
        };
        let all = "Audio File: voice.wav\nTimecodes File: ?script/a.txt\nKeyframes File: kf.txt";
        open(&mut app, LinkedFilesMode::Ask, all);
        let prompt = app.link_prompt_paths();
        for name in ["voice.wav", "a.txt", "kf.txt"] {
            assert!(prompt.contains(name), "{prompt}");
        }
        assert!(app.audio_path.is_none() && app.shell.loaded_keyframes.is_empty());
        open(&mut app, LinkedFilesMode::Always, all);
        assert_eq!(app.audio_path.as_ref(), Some(&wav));
        assert_eq!(app.shell.loaded_keyframes, vec![0, 2]);
        assert_eq!(app.shell.audio_markers.keyframes_ms, [0, 60]);
        open(&mut app, LinkedFilesMode::Never, "Timecodes File: b.txt");
        assert!(!app.has_link_prompt());
        assert_eq!(app.shell.timecodes_path, Some(root.join("a.txt")));
        open(&mut app, LinkedFilesMode::Always, "Timecodes File: b.txt");
        assert_eq!(app.audio_path.as_ref(), Some(&wav));
        assert_eq!(app.shell.keyframes_path, Some(root.join("kf.txt")));
        assert_eq!(app.shell.timecodes_path, Some(root.join("b.txt")));
        assert_eq!(app.shell.audio_markers.keyframes_ms, [0, 75]);
    }

    #[test]
    fn missing_invalid_or_remote_inputs_are_reported_not_substituted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut app = EditorApp::new_without_demo_media(EditorApp::default_untitled_script());
        app.autosave_cfg = autosave::AutosaveConfig::from_base_dir(root);
        app.shell.settings.general.autoload_linked_files = LinkedFilesMode::Always;
        let old = root.join("old.timecodes.txt");
        std::fs::write(&old, "# timestamp format v2\n0\n40\n80\n").unwrap();
        app.load_aux_timecodes_file(&old).unwrap();
        std::fs::write(root.join("bad.txt"), "bad timestamps\n").unwrap();
        let path = root.join("missing.ass");
        std::fs::write(
            &path,
            "[Script Info]\nScriptType: v4.00+\n\n[Aegisub Project Garbage]\n\
             Audio File: gone.wav\nTimecodes File: bad.txt\n\
             Keyframes File: \\\\remote-nas\\share\\other.txt\n",
        )
        .unwrap();
        app.open_file(&path).unwrap();
        let message = app.notice.as_deref().unwrap();
        for name in ["gone.wav", "bad.txt", "other.txt"] {
            assert!(message.contains(name), "{message}");
        }
        assert_eq!(app.shell.timecodes_path, Some(old));
        assert!(app.audio_path.is_none() && app.shell.keyframes_path.is_none());
    }
}
