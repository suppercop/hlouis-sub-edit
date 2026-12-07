use ass_core::AssTime;
use mkv_import::{
    MultiTrackMode, TrackPickerModel, convert_srt_events_to_ass, import_tracks_with_warnings,
    srt_plain_text_to_ass_into, srt_text_to_ass_into,
};
use mkv_subs::list_tracks;
use std::io::Cursor;

pub fn run(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    let mut out = String::new();
    srt_text_to_ass_into(&s, &mut out);
    assert!(std::str::from_utf8(out.as_bytes()).is_ok());

    out.clear();
    srt_plain_text_to_ass_into(&s, &mut out);
    assert!(std::str::from_utf8(out.as_bytes()).is_ok());

    let mut cur = Cursor::new(data);
    if let Ok(tracks) = list_tracks(&mut cur) {
        let mut picker = TrackPickerModel::from_tracks(&tracks);
        if let Some(first) = picker
            .rows()
            .iter()
            .find(|r| r.selectable)
            .map(|r| r.track_number)
        {
            let _ = picker.load_preview(Cursor::new(data), first, 5);
        }
        let nums: Vec<u64> = tracks.iter().take(4).map(|t| t.number).collect();
        let _ = import_tracks_with_warnings(
            Cursor::new(data),
            &nums,
            MultiTrackMode::MergeSeparateStyles,
        );
        let _ =
            import_tracks_with_warnings(Cursor::new(data), &nums, MultiTrackMode::SeparateScripts);
    }

    let srt_script = convert_srt_events_to_ass(
        &[(AssTime::ZERO, AssTime::from_cs(150), s.as_ref())],
        "FuzzTrack",
    );
    assert_eq!(srt_script.events().count(), 1);
}
