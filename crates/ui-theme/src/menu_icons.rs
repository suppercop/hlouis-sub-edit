//! Unified Futuristic Sci-Fi / Cyber-HUD vector icon atlas covering `File`, `Edit`,
//! `Subtitle`, `Timing`, `Video`, `Audio`, and `Automation` dropdown menu items, rasterized lazily
//! per `(theme_rev, slot_px)` from [`theme::Palette`] tokens (zero hard-coded colors, crisp at
//! 100%–200% DPI).

use crate::file_icons::{
    FileMenuIcon, IconColors, draw_chamfer_sheet, draw_hud_brackets, draw_modern_toolbar_file_icon,
};
use crate::icon_atlas::{IconAtlasBuilder, IconSlot, slot_uv, slot_uv_grid_inset};
use egui::{Color32, ColorImage, Rect};
use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};
use theme::Palette;

/// Number of icons in [`MenuIcon`].
pub const MENU_ICON_COUNT: usize = 182;

/// Number of columns used by [`build_menu_icon_atlas_padded`] to stay well below GPU `2048 px` max texture size.
pub const MENU_ATLAS_COLS: usize = 16;

/// Number of rows used by [`build_menu_icon_atlas_padded`].
pub const MENU_ATLAS_ROWS: usize = MENU_ICON_COUNT.div_ceil(MENU_ATLAS_COLS);

/// Unified vector icon identifiers across `File` (0..14), `Edit` (14..25), `Subtitle` (25..44),
/// `Timing` (44..52), `Video` (52..72), `Audio` (72..81, 92), `Automation` (81..92),
/// `View` (93..102), extended submenus (102..171), and Wave 18 toolbar/grid actions (171..=181).
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MenuIcon {
    // File (14)
    NewSubtitles = 0,
    OpenSubtitles = 1,
    OpenWithCharset = 2,
    OpenFromVideo = 3,
    OpenAutosaved = 4,
    SaveSubtitles = 5,
    SaveSubtitlesAs = 6,
    ExportSubtitles = 7,
    Recent = 8,
    Properties = 9,
    Attachments = 10,
    FontsCollector = 11,
    NewWindow = 12,
    Exit = 13,
    // Edit (11)
    Undo = 14,
    Redo = 15,
    Find = 16,
    FindReplace = 17,
    SpellCheck = 18,
    NormalizeToneMarks = 19,
    NormalizeToneMarksSelected = 20,
    SelectByStyle = 21,
    SelectByStyleQuick = 22,
    CleanWhitespace = 23,
    AutoSave = 24,
    // Subtitle (19)
    StylesManager = 25,
    StylingAssistant = 26,
    TranslationAssistant = 27,
    ResampleResolution = 28,
    SplitKaraoke = 29,
    SortAllLines = 30,
    SortSelectedLines = 31,
    SelectAll = 32,
    SecondSubOpen = 33,
    SecondSubFromVideo = 34,
    SecondSubMode = 35,
    SecondSubClose = 36,
    SelectLines = 37,
    ArrangeLines = 38,
    SecondSubTools = 39,
    SecondSubSave = 40,
    SecondSubCopyText = 41,
    SecondSubApplyTimingToMain = 42,
    SecondSubApplyMainToSecond = 43,
    // Timing (8)
    ShiftTimes = 44,
    TimingPostProcessor = 45,
    KanjiTimer = 46,
    SnapStartToVideo = 47,
    SnapEndToVideo = 48,
    SnapToScene = 49,
    ShiftToCurrentFrame = 50,
    JumpToNextSpeech = 51,
    // Video (20)
    OpenVideo = 52,
    CloseVideo = 53,
    UseDummyVideo = 54,
    ShowVideoDetails = 55,
    VideoTrack = 56,
    JumpTo = 57,
    Timecodes = 58,
    OpenTimecodes = 59,
    SaveTimecodes = 60,
    Keyframes = 61,
    OpenKeyframes = 62,
    SaveKeyframes = 63,
    CheckFrameAccuracy = 64,
    CheckYcbcrMatrix = 65,
    DetachVideo = 66,
    OverrideAspectRatio = 67,
    ShowOverscanMask = 68,
    HdrMode = 69,
    Deinterlaced = 70,
    AlignSubtitleToVideo = 71,
    // Audio (10)
    OpenAudio = 72,
    OpenAudioFromVideo = 73,
    CloseAudio = 74,
    AudioTrack = 75,
    BlankAudio = 76,
    NoiseAudio = 77,
    AudioEqualizer = 78,
    SpeedUp = 79,
    SpeedDown = 80,
    // Automation (11)
    AutomationManager = 81,
    KaraokeTemplater = 82,
    TemplateDoctor = 83,
    CleanTags = 84,
    SelectOverlaps = 85,
    StripTags = 86,
    FadeWorks = 87,
    BlurGlow = 88,
    MotionTracker = 89,
    ClipShape = 90,
    SvgImport = 91,
    // Audio Spatial Sound (tail slot preserving Automation indices 81..=91)
    SpatialSound = 92,
    // View (9)
    ViewMode = 93,
    TagsDisplayMode = 94,
    LayoutPresets = 95,
    LineFilter = 96,
    Theme = 97,
    Language = 98,
    CommandPalette = 99,
    Hotkeys = 100,
    Preferences = 101,
    // Extended Menu/Submenu/Checkbox/Help icons (69) -> total 171
    SelectVisible = 102,
    SortByStart = 103,
    SortByEnd = 104,
    SortByStyle = 105,
    SortByActor = 106,
    SortByEffect = 107,
    SortByLayer = 108,
    SecondSubReference = 109,
    SecondSubEditable = 110,
    ShowSecondColumn = 111,
    PreviewSecondOnVideo = 112,
    MakeTimesContinuous = 113,
    ContinuousChangeStart = 114,
    ContinuousChangeEnd = 115,
    JumpToStart = 116,
    JumpToEnd = 117,
    CloseTimecodes = 118,
    CloseKeyframes = 119,
    AspectDefault = 120,
    Aspect4x3 = 121,
    Aspect16x9 = 122,
    AspectCinematic = 123,
    AspectCustom = 124,
    ResetVideoPan = 125,
    HdrAuto = 126,
    HdrPassthrough = 127,
    HdrToneMap = 128,
    DeinterlaceAuto = 129,
    DeinterlaceTff = 130,
    DeinterlaceBff = 131,
    DeinterlaceOff = 132,
    SceneDetection = 133,
    SaveAudioClip = 134,
    SpatialAuto = 135,
    SpatialSystem = 136,
    SpatialHlouis = 137,
    SpatialOff = 138,
    ResetPlaybackSpeed = 139,
    ReloadAutoload = 140,
    AutoLeadin = 141,
    MacroFolder = 142,
    RunMacro = 143,
    ThemeSystem = 144,
    ThemeLight = 145,
    ThemeDark = 146,
    ThemeAqua = 147,
    EyeComfort = 148,
    LanguageEnglish = 149,
    LanguageVietnamese = 150,
    LayoutClassic = 151,
    LayoutTiming = 152,
    LayoutTypesetting = 153,
    LayoutCustom = 154,
    ViewModeFull = 155,
    ViewModeVideoSubs = 156,
    ViewModeAudioSubs = 157,
    ViewModeSubsOnly = 158,
    TagsShow = 159,
    TagsSimplify = 160,
    TagsHide = 161,
    ShowMainToolbar = 162,
    FilterAll = 163,
    FilterDialogue = 164,
    FilterKaraoke = 165,
    HelpTopics = 166,
    HelpOverview = 167,
    EventLog = 168,
    CheckUpdates = 169,
    About = 170,
    // Wave 18 Screenshot toolbar & Subtitle Grid context menu icons (11) -> total 182
    SaveSnapshot = 171,
    SaveRawFrame = 172,
    InsertSmartTiming = 173,
    DuplicateLines = 174,
    SwapLines = 175,
    Folding = 176,
    QuickFilter = 177,
    CutLines = 178,
    CopyLines = 179,
    PasteLines = 180,
    DeleteLines = 181,
}

impl MenuIcon {
    /// Alias of [`Self::TagsDisplayMode`] matching the compact `View -> Tags Mode` label.
    #[allow(non_upper_case_globals)]
    pub const TagsMode: Self = Self::TagsDisplayMode;

    /// All 182 menu icons in atlas slot order.
    pub const ALL: [Self; MENU_ICON_COUNT] = [
        Self::NewSubtitles,
        Self::OpenSubtitles,
        Self::OpenWithCharset,
        Self::OpenFromVideo,
        Self::OpenAutosaved,
        Self::SaveSubtitles,
        Self::SaveSubtitlesAs,
        Self::ExportSubtitles,
        Self::Recent,
        Self::Properties,
        Self::Attachments,
        Self::FontsCollector,
        Self::NewWindow,
        Self::Exit,
        Self::Undo,
        Self::Redo,
        Self::Find,
        Self::FindReplace,
        Self::SpellCheck,
        Self::NormalizeToneMarks,
        Self::NormalizeToneMarksSelected,
        Self::SelectByStyle,
        Self::SelectByStyleQuick,
        Self::CleanWhitespace,
        Self::AutoSave,
        Self::StylesManager,
        Self::StylingAssistant,
        Self::TranslationAssistant,
        Self::ResampleResolution,
        Self::SplitKaraoke,
        Self::SortAllLines,
        Self::SortSelectedLines,
        Self::SelectAll,
        Self::SecondSubOpen,
        Self::SecondSubFromVideo,
        Self::SecondSubMode,
        Self::SecondSubClose,
        Self::SelectLines,
        Self::ArrangeLines,
        Self::SecondSubTools,
        Self::SecondSubSave,
        Self::SecondSubCopyText,
        Self::SecondSubApplyTimingToMain,
        Self::SecondSubApplyMainToSecond,
        Self::ShiftTimes,
        Self::TimingPostProcessor,
        Self::KanjiTimer,
        Self::SnapStartToVideo,
        Self::SnapEndToVideo,
        Self::SnapToScene,
        Self::ShiftToCurrentFrame,
        Self::JumpToNextSpeech,
        Self::OpenVideo,
        Self::CloseVideo,
        Self::UseDummyVideo,
        Self::ShowVideoDetails,
        Self::VideoTrack,
        Self::JumpTo,
        Self::Timecodes,
        Self::OpenTimecodes,
        Self::SaveTimecodes,
        Self::Keyframes,
        Self::OpenKeyframes,
        Self::SaveKeyframes,
        Self::CheckFrameAccuracy,
        Self::CheckYcbcrMatrix,
        Self::DetachVideo,
        Self::OverrideAspectRatio,
        Self::ShowOverscanMask,
        Self::HdrMode,
        Self::Deinterlaced,
        Self::AlignSubtitleToVideo,
        Self::OpenAudio,
        Self::OpenAudioFromVideo,
        Self::CloseAudio,
        Self::AudioTrack,
        Self::BlankAudio,
        Self::NoiseAudio,
        Self::AudioEqualizer,
        Self::SpeedUp,
        Self::SpeedDown,
        Self::AutomationManager,
        Self::KaraokeTemplater,
        Self::TemplateDoctor,
        Self::CleanTags,
        Self::SelectOverlaps,
        Self::StripTags,
        Self::FadeWorks,
        Self::BlurGlow,
        Self::MotionTracker,
        Self::ClipShape,
        Self::SvgImport,
        Self::SpatialSound,
        Self::ViewMode,
        Self::TagsDisplayMode,
        Self::LayoutPresets,
        Self::LineFilter,
        Self::Theme,
        Self::Language,
        Self::CommandPalette,
        Self::Hotkeys,
        Self::Preferences,
        Self::SelectVisible,
        Self::SortByStart,
        Self::SortByEnd,
        Self::SortByStyle,
        Self::SortByActor,
        Self::SortByEffect,
        Self::SortByLayer,
        Self::SecondSubReference,
        Self::SecondSubEditable,
        Self::ShowSecondColumn,
        Self::PreviewSecondOnVideo,
        Self::MakeTimesContinuous,
        Self::ContinuousChangeStart,
        Self::ContinuousChangeEnd,
        Self::JumpToStart,
        Self::JumpToEnd,
        Self::CloseTimecodes,
        Self::CloseKeyframes,
        Self::AspectDefault,
        Self::Aspect4x3,
        Self::Aspect16x9,
        Self::AspectCinematic,
        Self::AspectCustom,
        Self::ResetVideoPan,
        Self::HdrAuto,
        Self::HdrPassthrough,
        Self::HdrToneMap,
        Self::DeinterlaceAuto,
        Self::DeinterlaceTff,
        Self::DeinterlaceBff,
        Self::DeinterlaceOff,
        Self::SceneDetection,
        Self::SaveAudioClip,
        Self::SpatialAuto,
        Self::SpatialSystem,
        Self::SpatialHlouis,
        Self::SpatialOff,
        Self::ResetPlaybackSpeed,
        Self::ReloadAutoload,
        Self::AutoLeadin,
        Self::MacroFolder,
        Self::RunMacro,
        Self::ThemeSystem,
        Self::ThemeLight,
        Self::ThemeDark,
        Self::ThemeAqua,
        Self::EyeComfort,
        Self::LanguageEnglish,
        Self::LanguageVietnamese,
        Self::LayoutClassic,
        Self::LayoutTiming,
        Self::LayoutTypesetting,
        Self::LayoutCustom,
        Self::ViewModeFull,
        Self::ViewModeVideoSubs,
        Self::ViewModeAudioSubs,
        Self::ViewModeSubsOnly,
        Self::TagsShow,
        Self::TagsSimplify,
        Self::TagsHide,
        Self::ShowMainToolbar,
        Self::FilterAll,
        Self::FilterDialogue,
        Self::FilterKaraoke,
        Self::HelpTopics,
        Self::HelpOverview,
        Self::EventLog,
        Self::CheckUpdates,
        Self::About,
        Self::SaveSnapshot,
        Self::SaveRawFrame,
        Self::InsertSmartTiming,
        Self::DuplicateLines,
        Self::SwapLines,
        Self::Folding,
        Self::QuickFilter,
        Self::CutLines,
        Self::CopyLines,
        Self::PasteLines,
        Self::DeleteLines,
    ];

    /// Atlas slot index (`0..MENU_ICON_COUNT`).
    #[inline]
    #[must_use]
    pub const fn slot_index(self) -> usize {
        self as usize
    }

    /// UV rectangle for this icon in the horizontal atlas produced by [`build_menu_icon_atlas`].
    #[inline]
    #[must_use]
    pub fn uv(self) -> Rect {
        slot_uv(self.slot_index(), MENU_ICON_COUNT)
    }

    /// `LINEAR`-safe half-texel-inset UV rectangle for padded 2D grid atlas cells of size `cell_px`.
    #[inline]
    #[must_use]
    pub fn uv_inset(self, cell_px: usize) -> Rect {
        slot_uv_grid_inset(self.slot_index(), MENU_ICON_COUNT, MENU_ATLAS_COLS, cell_px)
    }

    #[inline]
    const fn as_file(self) -> Option<FileMenuIcon> {
        match self {
            Self::NewSubtitles => Some(FileMenuIcon::NewSubtitles),
            Self::OpenSubtitles => Some(FileMenuIcon::OpenSubtitles),
            Self::OpenWithCharset => Some(FileMenuIcon::OpenWithCharset),
            Self::OpenFromVideo => Some(FileMenuIcon::OpenFromVideo),
            Self::OpenAutosaved => Some(FileMenuIcon::OpenAutosaved),
            Self::SaveSubtitles => Some(FileMenuIcon::SaveSubtitles),
            Self::SaveSubtitlesAs => Some(FileMenuIcon::SaveSubtitlesAs),
            Self::ExportSubtitles => Some(FileMenuIcon::ExportSubtitles),
            Self::Recent => Some(FileMenuIcon::Recent),
            Self::Properties => Some(FileMenuIcon::Properties),
            Self::Attachments => Some(FileMenuIcon::Attachments),
            Self::FontsCollector => Some(FileMenuIcon::FontsCollector),
            Self::NewWindow => Some(FileMenuIcon::NewWindow),
            Self::Exit => Some(FileMenuIcon::Exit),
            _ => None,
        }
    }
}

/// Builds a horizontal sprite-atlas [`egui::ColorImage`] containing all 182 [`MenuIcon`] glyphs
/// at `slot_px × slot_px` resolution themed strictly from `palette`.
#[must_use]
pub fn build_menu_icon_atlas(slot_px: usize, palette: &Palette) -> ColorImage {
    let mut atlas = IconAtlasBuilder::new(MENU_ICON_COUNT, slot_px);
    for icon in MenuIcon::ALL {
        let mut slot = atlas.slot(icon.slot_index());
        draw_menu_icon(&mut slot, icon, palette);
    }
    atlas.into_color_image()
}

/// Builds a `LINEAR`-filtering-safe 2D grid sprite atlas (`16 × 12` cells, `<= 2048 px` per
/// side even at 300% DPI) containing all 182 [`MenuIcon`] glyphs with `inner_px` artwork
/// resolution + `pad_px` (`>= 2 px`) transparent cell borders.
#[must_use]
pub fn build_menu_icon_atlas_padded(
    inner_px: usize,
    pad_px: usize,
    palette: &Palette,
) -> ColorImage {
    let mut atlas =
        IconAtlasBuilder::new_grid_padded(MENU_ICON_COUNT, inner_px, pad_px, MENU_ATLAS_COLS);
    for icon in MenuIcon::ALL {
        let mut slot = atlas.slot(icon.slot_index());
        draw_menu_icon(&mut slot, icon, palette);
    }
    atlas.into_color_image()
}

/// Draws one futuristic Cyber-HUD [`MenuIcon`] into `slot` using only `palette` tokens.
#[allow(clippy::too_many_lines)]
pub fn draw_menu_icon(slot: &mut IconSlot<'_>, icon: MenuIcon, palette: &Palette) {
    if let Some(f) = icon.as_file() {
        draw_modern_toolbar_file_icon(slot, f, palette);
        return;
    }
    let c = IconColors::from_palette(palette);
    match icon {
        MenuIcon::Undo => draw_undo(slot, &c),
        MenuIcon::Redo => draw_redo(slot, &c),
        MenuIcon::Find => draw_find(slot, &c),
        MenuIcon::FindReplace => draw_find_replace(slot, &c),
        MenuIcon::SpellCheck => draw_spell_check(slot, &c),
        MenuIcon::NormalizeToneMarks => draw_normalize_tones(slot, &c),
        MenuIcon::NormalizeToneMarksSelected => draw_normalize_tones_sel(slot, &c),
        MenuIcon::SelectByStyle => draw_select_by_style(slot, &c),
        MenuIcon::SelectByStyleQuick => draw_select_by_style_quick(slot, &c),
        MenuIcon::CleanWhitespace => draw_clean_whitespace(slot, &c),
        MenuIcon::AutoSave => draw_auto_save(slot, &c),
        MenuIcon::StylesManager => draw_styles_manager(slot, &c),
        MenuIcon::StylingAssistant => draw_styling_assistant(slot, &c),
        MenuIcon::TranslationAssistant => draw_translation_assistant(slot, &c),
        MenuIcon::ResampleResolution => draw_resample(slot, &c),
        MenuIcon::SplitKaraoke => draw_split_karaoke(slot, &c),
        MenuIcon::SortAllLines => draw_sort_all(slot, &c),
        MenuIcon::SortSelectedLines => draw_sort_selected(slot, &c),
        MenuIcon::SelectAll => draw_select_all(slot, &c),
        MenuIcon::SecondSubOpen => draw_second_open(slot, &c),
        MenuIcon::SecondSubFromVideo => draw_second_from_video(slot, &c),
        MenuIcon::SecondSubMode => draw_second_mode(slot, &c),
        MenuIcon::SecondSubClose => draw_second_close(slot, &c),
        MenuIcon::SelectLines => draw_select_lines(slot, &c),
        MenuIcon::ArrangeLines => draw_arrange_lines(slot, &c),
        MenuIcon::SecondSubTools => draw_second_sub_tools(slot, &c),
        MenuIcon::SecondSubSave => draw_second_sub_save(slot, &c),
        MenuIcon::SecondSubCopyText => draw_second_sub_copy_text(slot, &c),
        MenuIcon::SecondSubApplyTimingToMain => draw_second_sub_apply_timing_to_main(slot, &c),
        MenuIcon::SecondSubApplyMainToSecond => draw_second_sub_apply_main_to_second(slot, &c),
        MenuIcon::ShiftTimes => draw_shift_times(slot, &c),
        MenuIcon::TimingPostProcessor => draw_tpp(slot, &c),
        MenuIcon::KanjiTimer => draw_kanji_timer(slot, &c),
        MenuIcon::SnapStartToVideo => draw_snap_start_to_video(slot, &c),
        MenuIcon::SnapEndToVideo => draw_snap_end_to_video(slot, &c),
        MenuIcon::SnapToScene => draw_snap_to_scene(slot, &c),
        MenuIcon::ShiftToCurrentFrame => draw_shift_to_current_frame(slot, &c),
        MenuIcon::JumpToNextSpeech => draw_jump_to_next_speech(slot, &c),
        MenuIcon::OpenVideo => draw_open_video(slot, &c),
        MenuIcon::CloseVideo => draw_close_video(slot, &c),
        MenuIcon::UseDummyVideo => draw_dummy_video(slot, &c),
        MenuIcon::ShowVideoDetails => draw_video_details(slot, &c),
        MenuIcon::VideoTrack => draw_video_track(slot, &c),
        MenuIcon::JumpTo => draw_jump_to(slot, &c),
        MenuIcon::Timecodes => draw_timecodes(slot, &c),
        MenuIcon::OpenTimecodes => draw_open_timecodes(slot, &c),
        MenuIcon::SaveTimecodes => draw_save_timecodes(slot, &c),
        MenuIcon::Keyframes => draw_keyframes(slot, &c),
        MenuIcon::OpenKeyframes => draw_open_keyframes(slot, &c),
        MenuIcon::SaveKeyframes => draw_save_keyframes(slot, &c),
        MenuIcon::CheckFrameAccuracy => draw_check_frame_accuracy(slot, &c),
        MenuIcon::CheckYcbcrMatrix => draw_check_ycbcr_matrix(slot, &c),
        MenuIcon::DetachVideo => draw_detach_video(slot, &c),
        MenuIcon::OverrideAspectRatio => draw_override_ar(slot, &c),
        MenuIcon::ShowOverscanMask => draw_overscan_mask(slot, &c),
        MenuIcon::HdrMode => draw_hdr_mode(slot, &c),
        MenuIcon::Deinterlaced => draw_deinterlaced(slot, &c),
        MenuIcon::AlignSubtitleToVideo => draw_align_subtitle_to_video(slot, &c),
        MenuIcon::OpenAudio => draw_open_audio(slot, &c),
        MenuIcon::OpenAudioFromVideo => draw_open_audio_from_video(slot, &c),
        MenuIcon::CloseAudio => draw_close_audio(slot, &c),
        MenuIcon::AudioTrack => draw_audio_track(slot, &c),
        MenuIcon::BlankAudio => draw_blank_audio(slot, &c),
        MenuIcon::NoiseAudio => draw_noise_audio(slot, &c),
        MenuIcon::AudioEqualizer => draw_audio_equalizer(slot, &c),
        MenuIcon::SpeedUp => draw_speed_up(slot, &c),
        MenuIcon::SpeedDown => draw_speed_down(slot, &c),
        MenuIcon::AutomationManager => draw_automation_manager(slot, &c),
        MenuIcon::KaraokeTemplater => draw_karaoke_templater(slot, &c),
        MenuIcon::TemplateDoctor => draw_template_doctor(slot, &c),
        MenuIcon::CleanTags => draw_clean_tags(slot, &c),
        MenuIcon::SelectOverlaps => draw_select_overlaps(slot, &c),
        MenuIcon::StripTags => draw_strip_tags(slot, &c),
        MenuIcon::FadeWorks => draw_fadeworks(slot, &c),
        MenuIcon::BlurGlow => draw_blur_glow(slot, &c),
        MenuIcon::MotionTracker => draw_motion_tracker(slot, &c),
        MenuIcon::ClipShape => draw_clip_shape(slot, &c),
        MenuIcon::SvgImport => draw_svg_import(slot, &c),
        MenuIcon::SpatialSound => draw_spatial_sound(slot, &c),
        MenuIcon::ViewMode => draw_view_mode(slot, &c),
        MenuIcon::TagsDisplayMode => draw_tags_display_mode(slot, &c),
        MenuIcon::LayoutPresets => draw_layout_presets(slot, &c),
        MenuIcon::LineFilter => draw_line_filter(slot, &c),
        MenuIcon::Theme => draw_theme_icon(slot, &c),
        MenuIcon::Language => draw_language_icon(slot, &c),
        MenuIcon::CommandPalette => draw_command_palette(slot, &c),
        MenuIcon::Hotkeys => draw_hotkeys_icon(slot, &c),
        MenuIcon::Preferences => draw_preferences_icon(slot, &c),
        MenuIcon::SelectVisible => draw_select_visible(slot, &c),
        MenuIcon::SortByStart => draw_sort_by_start(slot, &c),
        MenuIcon::SortByEnd => draw_sort_by_end(slot, &c),
        MenuIcon::SortByStyle => draw_sort_by_style(slot, &c),
        MenuIcon::SortByActor => draw_sort_by_actor(slot, &c),
        MenuIcon::SortByEffect => draw_sort_by_effect(slot, &c),
        MenuIcon::SortByLayer => draw_sort_by_layer(slot, &c),
        MenuIcon::SecondSubReference => draw_second_sub_reference(slot, &c),
        MenuIcon::SecondSubEditable => draw_second_sub_editable(slot, &c),
        MenuIcon::ShowSecondColumn => draw_show_second_column(slot, &c),
        MenuIcon::PreviewSecondOnVideo => draw_preview_second_on_video(slot, &c),
        MenuIcon::MakeTimesContinuous => draw_make_times_continuous(slot, &c),
        MenuIcon::ContinuousChangeStart => draw_continuous_change_start(slot, &c),
        MenuIcon::ContinuousChangeEnd => draw_continuous_change_end(slot, &c),
        MenuIcon::JumpToStart => draw_jump_to_start(slot, &c),
        MenuIcon::JumpToEnd => draw_jump_to_end(slot, &c),
        MenuIcon::CloseTimecodes => draw_close_timecodes(slot, &c),
        MenuIcon::CloseKeyframes => draw_close_keyframes(slot, &c),
        MenuIcon::AspectDefault => draw_aspect_default(slot, &c),
        MenuIcon::Aspect4x3 => draw_aspect_4x3(slot, &c),
        MenuIcon::Aspect16x9 => draw_aspect_16x9(slot, &c),
        MenuIcon::AspectCinematic => draw_aspect_cinematic(slot, &c),
        MenuIcon::AspectCustom => draw_aspect_custom(slot, &c),
        MenuIcon::ResetVideoPan => draw_reset_video_pan(slot, &c),
        MenuIcon::HdrAuto => draw_hdr_auto(slot, &c),
        MenuIcon::HdrPassthrough => draw_hdr_passthrough(slot, &c),
        MenuIcon::HdrToneMap => draw_hdr_tone_map(slot, &c),
        MenuIcon::DeinterlaceAuto => draw_deinterlace_auto(slot, &c),
        MenuIcon::DeinterlaceTff => draw_deinterlace_tff(slot, &c),
        MenuIcon::DeinterlaceBff => draw_deinterlace_bff(slot, &c),
        MenuIcon::DeinterlaceOff => draw_deinterlace_off(slot, &c),
        MenuIcon::SceneDetection => draw_scene_detection(slot, &c),
        MenuIcon::SaveAudioClip => draw_save_audio_clip(slot, &c),
        MenuIcon::SpatialAuto => draw_spatial_auto(slot, &c),
        MenuIcon::SpatialSystem => draw_spatial_system(slot, &c),
        MenuIcon::SpatialHlouis => draw_spatial_hlouis(slot, &c),
        MenuIcon::SpatialOff => draw_spatial_off(slot, &c),
        MenuIcon::ResetPlaybackSpeed => draw_reset_playback_speed(slot, &c),
        MenuIcon::ReloadAutoload => draw_reload_autoload(slot, &c),
        MenuIcon::AutoLeadin => draw_auto_leadin(slot, &c),
        MenuIcon::MacroFolder => draw_macro_folder(slot, &c),
        MenuIcon::RunMacro => draw_run_macro(slot, &c),
        MenuIcon::ThemeSystem => draw_theme_system(slot, &c),
        MenuIcon::ThemeLight => draw_theme_light(slot, &c),
        MenuIcon::ThemeDark => draw_theme_dark(slot, &c),
        MenuIcon::ThemeAqua => draw_theme_aqua(slot, &c),
        MenuIcon::EyeComfort => draw_eye_comfort(slot, &c),
        MenuIcon::LanguageEnglish => draw_language_english(slot, &c, palette),
        MenuIcon::LanguageVietnamese => draw_language_vietnamese(slot, &c, palette),
        MenuIcon::LayoutClassic => draw_layout_classic(slot, &c),
        MenuIcon::LayoutTiming => draw_layout_timing(slot, &c),
        MenuIcon::LayoutTypesetting => draw_layout_typesetting(slot, &c),
        MenuIcon::LayoutCustom => draw_layout_custom(slot, &c),
        MenuIcon::ViewModeFull => draw_view_mode_full(slot, &c),
        MenuIcon::ViewModeVideoSubs => draw_view_mode_video_subs(slot, &c),
        MenuIcon::ViewModeAudioSubs => draw_view_mode_audio_subs(slot, &c),
        MenuIcon::ViewModeSubsOnly => draw_view_mode_subs_only(slot, &c),
        MenuIcon::TagsShow => draw_tags_show(slot, &c),
        MenuIcon::TagsSimplify => draw_tags_simplify(slot, &c),
        MenuIcon::TagsHide => draw_tags_hide(slot, &c),
        MenuIcon::ShowMainToolbar => draw_show_main_toolbar(slot, &c),
        MenuIcon::FilterAll => draw_filter_all(slot, &c),
        MenuIcon::FilterDialogue => draw_filter_dialogue(slot, &c),
        MenuIcon::FilterKaraoke => draw_filter_karaoke(slot, &c),
        MenuIcon::HelpTopics => draw_help_topics(slot, &c),
        MenuIcon::HelpOverview => draw_help_overview(slot, &c),
        MenuIcon::EventLog => draw_event_log(slot, &c),
        MenuIcon::CheckUpdates => draw_check_updates(slot, &c),
        MenuIcon::About => draw_about_icon(slot, &c),
        MenuIcon::SaveSnapshot => draw_save_snapshot(slot, &c),
        MenuIcon::SaveRawFrame => draw_save_raw_frame(slot, &c),
        MenuIcon::InsertSmartTiming => draw_insert_smart_timing(slot, &c),
        MenuIcon::DuplicateLines => draw_duplicate_lines(slot, &c),
        MenuIcon::SwapLines => draw_swap_lines(slot, &c),
        MenuIcon::Folding => draw_folding_icon(slot, &c),
        MenuIcon::QuickFilter => draw_quick_filter(slot, &c),
        MenuIcon::CutLines => draw_cut_lines(slot, &c),
        MenuIcon::CopyLines => draw_copy_lines(slot, &c),
        MenuIcon::PasteLines => draw_paste_lines(slot, &c),
        MenuIcon::DeleteLines => draw_delete_lines(slot, &c),
        _ => {}
    }
}

fn draw_undo(s: &mut IconSlot<'_>, c: &IconColors) {
    s.arc(8.4, 8.8, 4.8, 4.6, -PI * 0.88, PI * 0.45, 1.35, c.fg);
    s.fill_tri([2.6, 5.4], [5.8, 3.0], [5.6, 7.6], c.cyber);
    s.fill_circle(11.4, 11.4, 1.25, c.cyber);
}

fn draw_redo(s: &mut IconSlot<'_>, c: &IconColors) {
    s.arc(7.6, 8.8, 4.8, 4.6, PI * 0.55, PI * 1.88, 1.35, c.fg);
    s.fill_tri([13.4, 5.4], [10.2, 3.0], [10.4, 7.6], c.cyber);
    s.fill_circle(4.6, 11.4, 1.25, c.cyber);
}

fn draw_find(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(6.8, 6.8, 4.2, c.cyber_fill);
    s.stroke_circle(6.8, 6.8, 4.2, 1.2, c.fg);
    // Reticle cross inside lens
    s.line(4.4, 6.8, 9.2, 6.8, 0.9, c.cyber);
    s.line(6.8, 4.4, 6.8, 9.2, 0.9, c.cyber);
    s.fill_circle(6.8, 6.8, 1.0, c.cyber);
    // Ergonomic cyber handle
    s.line(9.8, 9.8, 13.6, 13.6, 1.65, c.cyber);
    s.line(9.8, 9.8, 13.4, 13.4, 1.0, c.fg);
}

fn draw_find_replace(s: &mut IconSlot<'_>, c: &IconColors) {
    // Upper-left source lens
    s.fill_circle(5.6, 5.6, 3.3, c.panel_fill);
    s.stroke_circle(5.6, 5.6, 3.3, 1.1, c.fg);
    s.line(8.0, 8.0, 10.4, 10.4, 1.2, c.fg);
    // Lower-right target node + swap chevron arrow
    s.fill_rect(8.6, 8.4, 14.0, 13.8, 0.9, c.cyber_fill);
    s.stroke_rect(8.6, 8.4, 14.0, 13.8, 0.9, 1.1, c.cyber);
    s.line(9.8, 11.1, 12.8, 11.1, 1.05, c.cyber);
    s.line(11.6, 9.6, 13.0, 11.1, 1.05, c.cyber);
    s.line(11.6, 12.6, 13.0, 11.1, 1.05, c.cyber);
    s.fill_circle(5.6, 5.6, 1.0, c.cyber);
}

fn draw_spell_check(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered shield / hologram verification plate with cyan tick
    s.fill_rect(2.4, 2.4, 13.6, 11.6, 1.2, c.panel_fill);
    s.stroke_rect(2.4, 2.4, 13.6, 11.6, 1.2, 1.05, c.fg);
    s.line(4.4, 4.8, 8.2, 4.8, 1.0, c.muted);
    // Bold glowing verification tick
    s.line(4.6, 9.2, 7.2, 12.0, 1.45, c.cyber);
    s.line(7.2, 12.0, 12.6, 5.4, 1.45, c.cyber);
    s.fill_circle(12.6, 5.4, 1.0, c.cyber);
}

fn draw_normalize_tones(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_hud_brackets(s, [2.0, 2.0, 14.0, 14.0], 2.2, 0.95, c.muted);
    // Stylized 'o' base ring with acute/diacritic cyan stabilizer above
    s.stroke_circle(8.0, 9.6, 3.0, 1.25, c.fg);
    s.line(6.4, 4.8, 10.0, 3.2, 1.35, c.cyber);
    s.fill_circle(10.0, 3.2, 1.05, c.cyber);
}

fn draw_normalize_tones_sel(s: &mut IconSlot<'_>, c: &IconColors) {
    // Highlighted selection stripe + diacritic node
    s.fill_rect(2.2, 5.6, 13.8, 13.4, 0.8, c.cyber_fill);
    s.stroke_rect(2.2, 5.6, 13.8, 13.4, 0.8, 1.0, c.cyber);
    s.stroke_circle(8.0, 9.6, 2.5, 1.2, c.fg);
    s.line(6.6, 3.8, 10.2, 2.2, 1.35, c.cyber);
    s.fill_circle(10.2, 2.2, 1.0, c.cyber);
}

fn draw_select_by_style(s: &mut IconSlot<'_>, c: &IconColors) {
    // Three stacked HUD layer bars with top & bottom highlighted
    s.fill_rect(2.4, 2.8, 13.6, 5.2, 0.6, c.cyber_fill);
    s.stroke_rect(2.4, 2.8, 13.6, 5.2, 0.6, 1.05, c.cyber);
    s.stroke_rect(2.4, 6.8, 11.4, 9.2, 0.6, 1.0, c.muted);
    s.fill_rect(2.4, 10.8, 13.6, 13.2, 0.6, c.cyber_fill);
    s.stroke_rect(2.4, 10.8, 13.6, 13.2, 0.6, 1.05, c.cyber);
    s.fill_circle(4.2, 4.0, 0.9, c.cyber);
    s.fill_circle(4.2, 12.0, 0.9, c.cyber);
}

fn draw_select_by_style_quick(s: &mut IconSlot<'_>, c: &IconColors) {
    // Layer stack + fast electric energy bolt
    s.line(2.2, 4.0, 9.6, 4.0, 1.15, c.muted);
    s.line(2.2, 8.0, 7.6, 8.0, 1.15, c.fg);
    s.line(2.2, 12.0, 9.2, 12.0, 1.15, c.muted);
    s.fill_tri([11.8, 2.0], [8.2, 8.4], [11.2, 8.4], c.cyber);
    s.fill_tri([13.8, 7.6], [10.0, 14.0], [10.6, 7.6], c.cyber);
}

fn draw_clean_whitespace(s: &mut IconSlot<'_>, c: &IconColors) {
    // Laser sweeper diagonal blade clearing dot-matrix debris
    s.line(3.0, 12.8, 12.2, 3.6, 1.5, c.fg);
    s.fill_circle(12.6, 3.2, 1.2, c.cyber);
    // Clean laser sweep swath lower-left
    s.fill_tri([2.2, 13.6], [7.8, 13.6], [5.8, 8.8], c.cyber_fill);
    s.line(2.6, 13.6, 8.4, 13.6, 1.2, c.cyber);
    // Micro spark dots
    s.fill_circle(11.6, 10.8, 0.85, c.cyber);
    s.fill_circle(13.4, 12.4, 0.75, c.muted);
}

fn draw_auto_save(s: &mut IconSlot<'_>, c: &IconColors) {
    // Sleek data chip + glowing emerald/cyan live orbital sync arc
    draw_chamfer_sheet(
        s,
        [3.0, 2.8, 13.0, 13.2],
        2.4,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.arc(8.0, 8.2, 5.8, 5.8, -FRAC_PI_4, PI * 0.85, 1.15, c.cyber);
    s.fill_rect(5.4, 3.2, 9.8, 6.2, 0.3, c.cyber_fill);
    s.fill_circle(8.0, 9.8, 1.5, c.cyber);
}

fn draw_styles_manager(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin docked style cards with cyan bridge link
    s.fill_rect(1.8, 2.6, 7.6, 13.4, 0.8, c.panel_fill);
    s.stroke_rect(1.8, 2.6, 7.6, 13.4, 0.8, 1.05, c.fg);
    s.fill_rect(8.4, 2.6, 14.2, 13.4, 0.8, c.cyber_fill);
    s.stroke_rect(8.4, 2.6, 14.2, 13.4, 0.8, 1.05, c.cyber);
    s.line(3.2, 5.4, 6.2, 5.4, 1.0, c.muted);
    s.line(9.8, 5.4, 12.8, 5.4, 1.0, c.cyber);
    s.line(6.4, 8.6, 9.6, 8.6, 1.25, c.cyber);
    s.fill_circle(6.4, 8.6, 0.9, c.cyber);
    s.fill_circle(9.6, 8.6, 0.9, c.cyber);
}

fn draw_styling_assistant(s: &mut IconSlot<'_>, c: &IconColors) {
    // Holographic magic styler beam + stacked HUD preview bars
    s.line(2.8, 13.2, 10.6, 5.4, 1.4, c.fg);
    s.fill_circle(11.6, 4.4, 1.7, c.cyber);
    s.line(11.6, 1.8, 11.6, 2.8, 1.0, c.cyber);
    s.line(13.4, 4.4, 14.4, 4.4, 1.0, c.cyber);
    s.line(8.8, 10.6, 13.8, 10.6, 1.1, c.cyber);
    s.line(7.4, 13.2, 13.8, 13.2, 1.1, c.muted);
}

fn draw_translation_assistant(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin overlapping cyber dialogue plates + directional translation vector
    s.fill_rect(1.8, 2.2, 9.6, 8.6, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 2.2, 9.6, 8.6, 0.9, 1.05, c.fg);
    s.line(3.6, 5.4, 7.6, 5.4, 1.1, c.fg);
    s.fill_rect(6.4, 7.4, 14.2, 13.8, 0.9, c.cyber_fill);
    s.stroke_rect(6.4, 7.4, 14.2, 13.8, 0.9, 1.05, c.cyber);
    s.line(8.2, 10.6, 12.4, 10.6, 1.15, c.cyber);
    // Transfer pip
    s.fill_circle(12.4, 4.2, 1.2, c.cyber);
    s.line(10.6, 4.2, 12.4, 4.2, 1.0, c.cyber);
    s.line(12.4, 4.2, 12.4, 6.2, 1.0, c.cyber);
}

fn draw_resample(s: &mut IconSlot<'_>, c: &IconColors) {
    // Outer target canvas + inner source sub-canvas + diagonal scale vector
    s.stroke_rect(1.8, 2.2, 14.2, 13.8, 0.8, 1.1, c.fg);
    s.fill_rect(2.2, 7.4, 8.4, 13.4, 0.5, c.cyber_fill);
    s.stroke_rect(2.2, 7.4, 8.4, 13.4, 0.5, 1.0, c.cyber);
    s.line(6.8, 9.4, 12.4, 4.0, 1.25, c.cyber);
    s.fill_tri([13.2, 3.2], [9.8, 3.6], [12.8, 6.6], c.cyber);
}

fn draw_split_karaoke(s: &mut IconSlot<'_>, c: &IconColors) {
    // Left and right audio/karaoke waveform blocks sliced by a vertical cyan beam
    s.fill_rect(2.0, 5.2, 6.4, 10.8, 0.7, c.panel_fill);
    s.stroke_rect(2.0, 5.2, 6.4, 10.8, 0.7, 1.05, c.fg);
    s.fill_rect(9.6, 5.2, 14.0, 10.8, 0.7, c.panel_fill);
    s.stroke_rect(9.6, 5.2, 14.0, 10.8, 0.7, 1.05, c.fg);
    // Vertical laser split beam
    s.line(8.0, 2.0, 8.0, 14.0, 1.35, c.cyber);
    s.fill_circle(8.0, 8.0, 1.15, c.cyber);
}

fn draw_sort_all(s: &mut IconSlot<'_>, c: &IconColors) {
    // Ascending/descending staggered bars + downward cyan sort vector
    s.line(2.2, 3.8, 9.2, 3.8, 1.35, c.fg);
    s.line(2.2, 7.8, 7.4, 7.8, 1.35, c.muted);
    s.line(2.2, 11.8, 5.6, 11.8, 1.35, c.cyber);
    s.line(11.6, 3.0, 11.6, 12.0, 1.3, c.cyber);
    s.fill_tri([11.6, 13.8], [9.0, 10.4], [14.2, 10.4], c.cyber);
}

fn draw_sort_selected(s: &mut IconSlot<'_>, c: &IconColors) {
    // Selected bracket zone around bars + sort arrow
    s.fill_rect(1.8, 5.6, 8.8, 13.4, 0.7, c.cyber_fill);
    s.stroke_rect(1.8, 5.6, 8.8, 13.4, 0.7, 1.0, c.cyber);
    s.line(3.0, 7.6, 7.4, 7.6, 1.15, c.fg);
    s.line(3.0, 11.0, 6.2, 11.0, 1.15, c.fg);
    s.line(11.8, 3.0, 11.8, 12.0, 1.3, c.cyber);
    s.fill_tri([11.8, 13.8], [9.2, 10.4], [14.4, 10.4], c.cyber);
}

fn draw_select_all(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_hud_brackets(s, [2.0, 2.0, 14.0, 14.0], 2.6, 1.15, c.cyber);
    s.fill_rect(4.0, 4.0, 12.0, 12.0, 0.6, c.cyber_fill);
    s.line(5.0, 5.8, 11.0, 5.8, 1.15, c.fg);
    s.line(5.0, 8.0, 11.0, 8.0, 1.15, c.fg);
    s.line(5.0, 10.2, 11.0, 10.2, 1.15, c.fg);
}

fn draw_second_open(s: &mut IconSlot<'_>, c: &IconColors) {
    // Primary rail muted + bright secondary track card below
    s.stroke_rect(2.0, 2.4, 13.6, 6.4, 0.7, 1.0, c.muted);
    s.fill_rect(2.4, 8.2, 14.0, 13.6, 0.8, c.cyber_fill);
    s.stroke_rect(2.4, 8.2, 14.0, 13.6, 0.8, 1.1, c.cyber);
    s.line(4.4, 10.9, 11.6, 10.9, 1.2, c.fg);
    s.fill_circle(12.2, 4.4, 1.0, c.cyber);
}

fn draw_second_from_video(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 2.4, 14.0, 10.2, 0.8, c.panel_fill);
    s.stroke_rect(2.0, 2.4, 14.0, 10.2, 0.8, 1.05, c.fg);
    s.fill_tri([6.6, 4.4], [6.6, 8.2], [10.2, 6.3], c.fg);
    // Dual cyber subtitle rails underneath
    s.line(2.4, 11.8, 13.6, 11.8, 1.1, c.muted);
    s.line(2.4, 14.0, 13.6, 14.0, 1.25, c.cyber);
}

fn draw_second_mode(s: &mut IconSlot<'_>, c: &IconColors) {
    // Dual tracks + mode toggle orbital switch
    s.stroke_rect(2.0, 2.6, 11.6, 7.0, 0.7, 1.0, c.muted);
    s.fill_rect(2.0, 9.0, 11.6, 13.4, 0.7, c.cyber_fill);
    s.stroke_rect(2.0, 9.0, 11.6, 13.4, 0.7, 1.05, c.cyber);
    s.line(13.2, 3.2, 13.2, 12.8, 1.2, c.fg);
    s.fill_circle(13.2, 10.6, 1.65, c.cyber);
}

fn draw_second_close(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 3.0, 11.6, 12.6, 0.8, 1.0, c.muted);
    s.line(3.6, 7.8, 8.2, 7.8, 1.0, c.muted);
    // Bold crimson disconnect X badge bottom-right
    s.fill_circle(11.4, 11.2, 3.1, c.err_fill);
    s.stroke_circle(11.4, 11.2, 3.0, 1.0, c.err);
    s.line(9.8, 9.6, 13.0, 12.8, 1.25, c.err);
    s.line(13.0, 9.6, 9.8, 12.8, 1.25, c.err);
    let _ = FRAC_PI_2;
}

fn draw_select_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Stacked script rows + highlighted middle cyber selection pill + filter/check pip
    s.line(2.2, 3.8, 8.2, 3.8, 1.15, c.muted);
    s.fill_rect(1.8, 6.2, 9.4, 9.8, 0.7, c.cyber_fill);
    s.stroke_rect(1.8, 6.2, 9.4, 9.8, 0.7, 1.0, c.cyber);
    s.line(3.2, 8.0, 8.0, 8.0, 1.1, c.fg);
    s.line(2.2, 12.2, 7.6, 12.2, 1.15, c.muted);
    // Target filter funnel & check mark right
    s.fill_tri([10.0, 3.0], [14.4, 3.0], [12.2, 6.8], c.cyber);
    s.line(12.2, 6.6, 12.2, 9.2, 1.2, c.fg);
    s.line(10.0, 11.8, 11.6, 13.4, 1.3, c.cyber);
    s.line(11.6, 13.4, 14.4, 10.2, 1.3, c.cyber);
}

fn draw_arrange_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Reorder rails left + bidirectional swap chevrons right
    s.fill_rect(2.0, 2.8, 8.2, 6.0, 0.6, c.panel_fill);
    s.stroke_rect(2.0, 2.8, 8.2, 6.0, 0.6, 1.0, c.fg);
    s.fill_rect(2.0, 10.0, 8.2, 13.2, 0.6, c.cyber_fill);
    s.stroke_rect(2.0, 10.0, 8.2, 13.2, 0.6, 1.0, c.cyber);
    s.line(12.0, 3.6, 12.0, 12.4, 1.25, c.fg);
    s.fill_tri([12.0, 2.0], [9.8, 5.2], [14.2, 5.2], c.cyber);
    s.fill_tri([12.0, 14.0], [9.8, 10.8], [14.2, 10.8], c.cyber);
}

fn draw_second_sub_tools(s: &mut IconSlot<'_>, c: &IconColors) {
    // Muted main plate top + active second-sub rail + cyber precision node bottom-right
    s.stroke_rect(1.8, 2.4, 11.8, 6.4, 0.7, 1.0, c.muted);
    s.line(3.4, 4.4, 9.6, 4.4, 1.0, c.muted);
    s.fill_rect(1.8, 8.0, 10.2, 12.6, 0.7, c.cyber_fill);
    s.stroke_rect(1.8, 8.0, 10.2, 12.6, 0.7, 1.0, c.cyber);
    s.line(3.4, 10.3, 8.2, 10.3, 1.1, c.fg);
    // Utility precision core node
    s.fill_circle(11.8, 11.4, 2.8, c.panel_fill);
    s.stroke_circle(11.8, 11.4, 2.6, 1.1, c.cyber);
    s.fill_circle(11.8, 11.4, 1.0, c.fg);
}

fn draw_second_sub_save(s: &mut IconSlot<'_>, c: &IconColors) {
    // Muted main subtitle track header + chamfered save cartridge below
    s.stroke_rect(2.0, 2.0, 12.0, 5.2, 0.5, 0.95, c.muted);
    draw_chamfer_sheet(
        s,
        [2.6, 6.2, 13.8, 14.2],
        2.0,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.fill_rect(5.0, 6.8, 9.6, 9.4, 0.3, c.cyber_fill);
    s.fill_circle(8.2, 11.8, 1.4, c.cyber);
}

fn draw_second_sub_copy_text(s: &mut IconSlot<'_>, c: &IconColors) {
    // Upper main card + lower second-sub card + upward text transfer chevron
    s.stroke_rect(2.0, 2.0, 10.6, 6.4, 0.7, 1.05, c.fg);
    s.line(3.6, 4.2, 8.8, 4.2, 1.05, c.fg);
    s.fill_rect(2.0, 9.6, 10.6, 14.0, 0.7, c.cyber_fill);
    s.stroke_rect(2.0, 9.6, 10.6, 14.0, 0.7, 1.0, c.cyber);
    s.line(12.8, 12.6, 12.8, 4.6, 1.35, c.cyber);
    s.fill_tri([12.8, 2.4], [10.4, 5.8], [15.0, 5.8], c.cyber);
}

fn draw_second_sub_apply_timing_to_main(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin horizontal interval bars + upward cyan timing sync vector
    s.line(2.2, 4.0, 9.4, 4.0, 1.5, c.fg);
    s.fill_circle(2.2, 4.0, 1.2, c.fg);
    s.fill_circle(9.4, 4.0, 1.2, c.fg);
    s.line(2.2, 12.0, 9.4, 12.0, 1.5, c.cyber);
    s.fill_circle(2.2, 12.0, 1.2, c.cyber);
    s.fill_circle(9.4, 12.0, 1.2, c.cyber);
    s.line(12.6, 11.8, 12.6, 4.8, 1.3, c.cyber);
    s.fill_tri([12.6, 2.6], [10.4, 5.8], [14.8, 5.8], c.cyber);
}

fn draw_second_sub_apply_main_to_second(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin horizontal interval bars + downward cyan timing sync vector
    s.line(2.2, 4.0, 9.4, 4.0, 1.5, c.cyber);
    s.fill_circle(2.2, 4.0, 1.2, c.cyber);
    s.fill_circle(9.4, 4.0, 1.2, c.cyber);
    s.line(2.2, 12.0, 9.4, 12.0, 1.5, c.fg);
    s.fill_circle(2.2, 12.0, 1.2, c.fg);
    s.fill_circle(9.4, 12.0, 1.2, c.fg);
    s.line(12.6, 4.2, 12.6, 11.4, 1.3, c.cyber);
    s.fill_tri([12.6, 13.6], [10.4, 10.2], [14.8, 10.2], c.cyber);
}

fn draw_shift_times(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered cyber clock face + right shift delta vector
    s.fill_circle(6.8, 7.6, 4.6, c.panel_fill);
    s.stroke_circle(6.8, 7.6, 4.6, 1.15, c.fg);
    s.line(6.8, 7.6, 6.8, 4.4, 1.2, c.cyber);
    s.line(6.8, 7.6, 9.4, 7.6, 1.2, c.fg);
    s.line(8.8, 12.8, 13.6, 12.8, 1.35, c.cyber);
    s.fill_tri([14.6, 12.8], [11.8, 10.6], [11.8, 14.8], c.cyber);
}

fn draw_tpp(s: &mut IconSlot<'_>, c: &IconColors) {
    // Three precision timing post-processor rails + cyan calibration nodes
    for (y, node_x) in [(3.8, 5.2), (8.0, 10.8), (12.2, 6.8)] {
        s.line(2.2, y, 13.8, y, 1.1, c.muted);
        s.fill_circle(node_x, y, 1.7, c.cyber);
        s.stroke_circle(node_x, y, 1.7, 0.85, c.fg);
    }
}

fn draw_kanji_timer(s: &mut IconSlot<'_>, c: &IconColors) {
    // Stylized kanji cross/gate left + linked karaoke timing pulse right
    draw_hud_brackets(s, [1.8, 2.2, 14.2, 13.8], 2.2, 1.0, c.muted);
    s.line(3.2, 5.4, 8.2, 5.4, 1.25, c.fg);
    s.line(5.7, 3.2, 5.7, 12.6, 1.25, c.fg);
    s.line(3.4, 9.2, 8.0, 9.2, 1.1, c.cyber);
    // Right timing link nodes
    s.fill_rect(9.4, 4.2, 12.8, 6.8, 0.5, c.cyber_fill);
    s.stroke_rect(9.4, 4.2, 12.8, 6.8, 0.5, 0.95, c.cyber);
    s.fill_rect(9.4, 9.2, 12.8, 11.8, 0.5, c.panel_fill);
    s.stroke_rect(9.4, 9.2, 12.8, 11.8, 0.5, 0.95, c.fg);
}

fn draw_snap_start_to_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Solid video frame boundary bar on left + leftward snap chevron
    s.line(3.0, 2.4, 3.0, 13.6, 1.85, c.fg);
    s.fill_rect(10.0, 4.6, 14.0, 11.4, 0.7, c.cyber_fill);
    s.stroke_rect(10.0, 4.6, 14.0, 11.4, 0.7, 1.0, c.cyber);
    s.line(9.6, 8.0, 5.2, 8.0, 1.35, c.cyber);
    s.fill_tri([4.0, 8.0], [7.2, 5.4], [7.2, 10.6], c.cyber);
}

fn draw_snap_end_to_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Solid video frame boundary bar on right + rightward snap chevron
    s.line(13.0, 2.4, 13.0, 13.6, 1.85, c.fg);
    s.fill_rect(2.0, 4.6, 6.0, 11.4, 0.7, c.cyber_fill);
    s.stroke_rect(2.0, 4.6, 6.0, 11.4, 0.7, 1.0, c.cyber);
    s.line(6.4, 8.0, 10.8, 8.0, 1.35, c.cyber);
    s.fill_tri([12.0, 8.0], [8.8, 5.4], [8.8, 10.6], c.cyber);
}

fn draw_snap_to_scene(s: &mut IconSlot<'_>, c: &IconColors) {
    // Keyframe diamond core + clamping snap gates on left & right
    s.line(2.4, 3.0, 2.4, 13.0, 1.35, c.fg);
    s.line(13.6, 3.0, 13.6, 13.0, 1.35, c.fg);
    s.fill_tri([8.0, 3.4], [4.6, 8.0], [8.0, 8.0], c.cyber);
    s.fill_tri([8.0, 3.4], [11.4, 8.0], [8.0, 8.0], c.cyber_fill);
    s.fill_tri([8.0, 12.6], [4.6, 8.0], [11.4, 8.0], c.cyber);
}

fn draw_shift_to_current_frame(s: &mut IconSlot<'_>, c: &IconColors) {
    // Centered video frame reticle + converging arrows onto current frame bar
    s.line(8.0, 2.2, 8.0, 13.8, 1.7, c.cyber);
    s.line(2.0, 8.0, 5.4, 8.0, 1.2, c.fg);
    s.fill_tri([6.4, 8.0], [4.0, 5.8], [4.0, 10.2], c.fg);
    s.line(14.0, 8.0, 10.6, 8.0, 1.2, c.fg);
    s.fill_tri([9.6, 8.0], [12.0, 5.8], [12.0, 10.2], c.fg);
}

fn draw_jump_to_next_speech(s: &mut IconSlot<'_>, c: &IconColors) {
    // Speech waveform pulse left + crisp cyan jump arrow onto next voice gate
    s.line(2.6, 10.2, 2.6, 5.8, 1.25, c.muted);
    s.line(4.8, 12.4, 4.8, 3.6, 1.35, c.fg);
    s.line(7.0, 10.8, 7.0, 5.2, 1.25, c.cyber);
    s.line(9.2, 8.0, 12.2, 8.0, 1.35, c.cyber);
    s.fill_tri([14.0, 8.0], [10.8, 5.2], [10.8, 10.8], c.cyber);
    s.line(14.2, 3.4, 14.2, 12.6, 1.2, c.fg);
}

fn draw_open_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Wide Cyber-HUD viewport frame + sprocket notches + luminous cyan play aperture
    s.fill_rect(1.8, 3.0, 14.2, 13.0, 1.0, c.panel_fill);
    s.stroke_rect(1.8, 3.0, 14.2, 13.0, 1.0, 1.1, c.fg);
    for x in [4.0, 8.0, 12.0] {
        s.line(x, 3.2, x, 4.4, 0.9, c.muted);
        s.line(x, 11.6, x, 12.8, 0.9, c.muted);
    }
    s.fill_tri([6.4, 5.6], [6.4, 10.4], [10.8, 8.0], c.cyber);
}

fn draw_close_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Dimmed viewport + high-contrast error X badge bottom-right
    s.fill_rect(1.8, 3.2, 12.2, 11.4, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 3.2, 12.2, 11.4, 0.9, 1.05, c.muted);
    s.line(4.4, 7.3, 8.2, 7.3, 1.0, c.muted);
    s.fill_circle(11.4, 11.2, 3.2, c.err_fill);
    s.stroke_circle(11.4, 11.2, 3.2, 1.05, c.err);
    s.line(9.8, 9.6, 13.0, 12.8, 1.25, c.err);
    s.line(13.0, 9.6, 9.8, 12.8, 1.25, c.err);
}

fn draw_dummy_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Synthetic calibration canvas: HUD corner brackets + checkerboard grid tiles
    draw_hud_brackets(s, [1.8, 2.6, 14.2, 13.4], 2.6, 1.15, c.fg);
    s.fill_rect(4.2, 4.6, 7.8, 7.8, 0.4, c.cyber_fill);
    s.stroke_rect(4.2, 4.6, 7.8, 7.8, 0.4, 0.85, c.cyber);
    s.fill_rect(8.2, 8.2, 11.8, 11.4, 0.4, c.cyber_fill);
    s.stroke_rect(8.2, 8.2, 11.8, 11.4, 0.4, 0.85, c.cyber);
    s.fill_rect(8.2, 4.6, 11.8, 7.8, 0.4, c.panel_fill);
    s.fill_rect(4.2, 8.2, 7.8, 11.4, 0.4, c.panel_fill);
}

fn draw_video_details(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered monitor telemetry panel + cyan "i" beacon + metadata bars
    s.fill_rect(1.8, 2.6, 14.2, 13.4, 1.0, c.panel_fill);
    s.stroke_rect(1.8, 2.6, 14.2, 13.4, 1.0, 1.1, c.fg);
    s.fill_circle(5.0, 5.4, 1.05, c.cyber);
    s.line(5.0, 7.4, 5.0, 11.2, 1.45, c.cyber);
    s.line(7.8, 5.6, 12.4, 5.6, 1.1, c.fg);
    s.line(7.8, 8.2, 12.4, 8.2, 1.1, c.cyber);
    s.line(7.8, 10.8, 11.4, 10.8, 1.1, c.muted);
}

fn draw_video_track(s: &mut IconSlot<'_>, c: &IconColors) {
    // Stacked video stream lanes with illuminated active channel selector node
    s.fill_rect(2.0, 3.0, 14.0, 6.2, 0.7, c.panel_fill);
    s.stroke_rect(2.0, 3.0, 14.0, 6.2, 0.7, 0.95, c.muted);
    s.fill_rect(2.0, 8.8, 14.0, 13.0, 0.7, c.cyber_fill);
    s.stroke_rect(2.0, 8.8, 14.0, 13.0, 0.7, 1.1, c.cyber);
    s.fill_tri([4.0, 9.7], [4.0, 12.1], [6.2, 10.9], c.cyber);
    s.line(7.8, 10.9, 12.4, 10.9, 1.1, c.fg);
}

fn draw_jump_to(s: &mut IconSlot<'_>, c: &IconColors) {
    // Precision targeting arrow leaping straight onto a frame gate bar
    s.line(12.4, 2.6, 12.4, 13.4, 1.6, c.fg);
    s.stroke_circle(12.4, 8.0, 2.0, 0.95, c.cyber);
    s.line(2.0, 8.0, 8.2, 8.0, 1.45, c.cyber);
    s.fill_tri([10.4, 8.0], [7.2, 5.2], [7.2, 10.8], c.cyber);
}

fn draw_timecodes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber chronometer ring with VFR tick notches + bottom timestamp rail
    s.fill_circle(8.0, 6.8, 4.4, c.panel_fill);
    s.stroke_circle(8.0, 6.8, 4.4, 1.1, c.fg);
    s.line(8.0, 6.8, 8.0, 3.8, 1.2, c.cyber);
    s.line(8.0, 6.8, 10.4, 8.2, 1.1, c.cyber);
    s.line(2.2, 13.4, 13.8, 13.4, 1.15, c.muted);
    for x in [3.2, 8.0, 12.8] {
        s.line(x, 12.0, x, 13.8, 1.0, c.cyber);
    }
}

fn draw_open_timecodes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered timecode document sheet + glowing cyan clock dial badge
    draw_chamfer_sheet(
        s,
        [2.0, 2.0, 10.6, 12.2],
        2.2,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.line(3.8, 5.2, 7.6, 5.2, 1.0, c.muted);
    s.line(3.8, 7.6, 6.8, 7.6, 1.0, c.muted);
    s.fill_circle(11.0, 10.8, 3.2, c.cyber_fill);
    s.stroke_circle(11.0, 10.8, 3.2, 1.1, c.cyber);
    s.line(11.0, 10.8, 11.0, 8.8, 1.1, c.fg);
    s.line(11.0, 10.8, 12.6, 10.8, 1.1, c.cyber);
}

fn draw_save_timecodes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clock dial top + downward cyan write vector onto timecode bar
    s.stroke_circle(6.2, 5.6, 3.4, 1.1, c.fg);
    s.line(6.2, 5.6, 6.2, 3.4, 1.05, c.cyber);
    s.line(6.2, 5.6, 8.0, 5.6, 1.05, c.fg);
    s.line(11.8, 3.2, 11.8, 9.6, 1.35, c.cyber);
    s.fill_tri([11.8, 11.6], [9.4, 8.4], [14.2, 8.4], c.cyber);
    s.fill_rect(2.2, 12.2, 13.8, 14.2, 0.5, c.cyber_fill);
    s.stroke_rect(2.2, 12.2, 13.8, 14.2, 0.5, 0.95, c.cyber);
}

fn draw_keyframes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Timeline rail studded with 3 diamond keyframe markers (center highlighted)
    s.line(1.8, 8.0, 14.2, 8.0, 1.1, c.muted);
    for (cx, r, col) in [(3.4, 1.8, c.fg), (12.6, 1.8, c.fg)] {
        s.fill_tri([cx, 8.0 - r], [cx - r, 8.0], [cx + r, 8.0], col);
        s.fill_tri([cx, 8.0 + r], [cx - r, 8.0], [cx + r, 8.0], col);
    }
    s.fill_tri([8.0, 3.8], [4.8, 8.0], [11.2, 8.0], c.cyber);
    s.fill_tri([8.0, 12.2], [4.8, 8.0], [11.2, 8.0], c.cyber);
    s.fill_circle(8.0, 8.0, 1.1, c.fg);
}

fn draw_open_keyframes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered sheet + glowing cyan keyframe diamond foreground badge
    draw_chamfer_sheet(
        s,
        [2.0, 2.0, 10.6, 12.2],
        2.2,
        c.panel_fill,
        c.fg,
        c.cyber_fill,
    );
    s.line(3.8, 6.2, 7.0, 6.2, 1.0, c.muted);
    s.fill_tri([11.2, 6.4], [7.6, 10.4], [14.8, 10.4], c.cyber);
    s.fill_tri([11.2, 14.4], [7.6, 10.4], [14.8, 10.4], c.cyber_fill);
    s.line(11.2, 6.4, 14.6, 10.4, 0.9, c.fg);
    s.line(14.6, 10.4, 11.2, 14.4, 0.9, c.fg);
}

fn draw_save_keyframes(s: &mut IconSlot<'_>, c: &IconColors) {
    // Upper diamond keyframe + downward cyan save arrow into slot
    s.fill_tri([5.8, 2.4], [2.4, 6.0], [9.2, 6.0], c.fg);
    s.fill_tri([5.8, 9.6], [2.4, 6.0], [9.2, 6.0], c.cyber_fill);
    s.line(11.8, 3.0, 11.8, 9.6, 1.35, c.cyber);
    s.fill_tri([11.8, 11.6], [9.4, 8.4], [14.2, 8.4], c.cyber);
    s.fill_rect(2.2, 12.2, 13.8, 14.2, 0.5, c.panel_fill);
    s.stroke_rect(2.2, 12.2, 13.8, 14.2, 0.5, 1.0, c.fg);
}

fn draw_check_frame_accuracy(s: &mut IconSlot<'_>, c: &IconColors) {
    // Film caliper brackets + center frame cell + bold cyan calibration check
    draw_hud_brackets(s, [1.8, 2.2, 14.2, 13.8], 2.6, 1.1, c.fg);
    s.fill_rect(3.6, 4.0, 12.4, 12.0, 0.7, c.cyber_fill);
    s.line(4.8, 8.2, 7.2, 10.8, 1.45, c.cyber);
    s.line(7.2, 10.8, 11.6, 5.2, 1.45, c.cyber);
    s.fill_circle(11.6, 5.2, 0.95, c.fg);
}

fn draw_check_ycbcr_matrix(s: &mut IconSlot<'_>, c: &IconColors) {
    // Tri-channel Y/Cb/Cr colorimetry prism nodes + matrix grid links
    s.line(8.0, 4.0, 4.2, 11.4, 1.15, c.muted);
    s.line(8.0, 4.0, 11.8, 11.4, 1.15, c.muted);
    s.line(4.2, 11.4, 11.8, 11.4, 1.15, c.muted);
    s.fill_circle(8.0, 4.0, 2.2, c.fg);
    s.fill_circle(4.2, 11.4, 2.2, c.cyber);
    s.fill_circle(11.8, 11.4, 2.2, c.warn);
    s.stroke_circle(8.0, 4.0, 2.2, 0.85, c.cyber);
}

fn draw_detach_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Base dock window bottom-left + floating popped-out cyan frame top-right
    s.fill_rect(1.8, 6.2, 9.8, 14.0, 0.8, c.panel_fill);
    s.stroke_rect(1.8, 6.2, 9.8, 14.0, 0.8, 1.05, c.muted);
    s.fill_rect(6.2, 2.0, 14.2, 9.2, 0.8, c.cyber_fill);
    s.stroke_rect(6.2, 2.0, 14.2, 9.2, 0.8, 1.15, c.cyber);
    s.line(4.2, 11.6, 10.8, 5.0, 1.35, c.fg);
    s.fill_tri([12.2, 3.6], [8.6, 3.8], [12.0, 7.2], c.cyber);
}

fn draw_override_ar(s: &mut IconSlot<'_>, c: &IconColors) {
    // Outer wide 16:9 box crossed by highlighted tall/4:3 proportion frame
    s.stroke_rect(1.8, 4.4, 14.2, 11.6, 0.7, 1.05, c.fg);
    s.fill_rect(4.4, 2.2, 11.6, 13.8, 0.7, c.cyber_fill);
    s.stroke_rect(4.4, 2.2, 11.6, 13.8, 0.7, 1.1, c.cyber);
    s.fill_circle(8.0, 8.0, 1.1, c.fg);
}

fn draw_overscan_mask(s: &mut IconSlot<'_>, c: &IconColors) {
    // Outer frame + concentric action/title-safe HUD overscan zone
    s.stroke_rect(1.8, 2.6, 14.2, 13.4, 0.8, 1.1, c.fg);
    s.fill_rect(4.2, 4.8, 11.8, 11.2, 0.5, c.cyber_fill);
    s.stroke_rect(4.2, 4.8, 11.8, 11.2, 0.5, 1.0, c.cyber);
    draw_hud_brackets(s, [3.0, 3.6, 13.0, 12.4], 1.8, 0.85, c.muted);
}

fn draw_hdr_mode(s: &mut IconSlot<'_>, c: &IconColors) {
    // High-dynamic-range luminance star & wide-gamut outer aura
    s.fill_circle(8.0, 8.0, 2.6, c.cyber);
    s.stroke_circle(8.0, 8.0, 4.6, 1.05, c.warn);
    for angle in [0.0, FRAC_PI_4, FRAC_PI_2, 3.0 * FRAC_PI_4] {
        let (sin_a, cos_a) = angle.sin_cos();
        s.line(
            8.0 - cos_a * 6.4,
            8.0 - sin_a * 6.4,
            8.0 + cos_a * 6.4,
            8.0 + sin_a * 6.4,
            1.1,
            c.fg,
        );
    }
    s.fill_circle(8.0, 8.0, 1.5, c.cyber);
}

fn draw_deinterlaced(s: &mut IconSlot<'_>, c: &IconColors) {
    // Left comb scanlines resolving across center divider into smooth progressive field
    for y in [3.4, 5.8, 8.2, 10.6, 13.0] {
        s.line(2.0, y, 7.2, y, 1.15, c.fg);
    }
    s.line(8.0, 2.4, 8.0, 13.6, 1.2, c.cyber);
    s.fill_rect(9.0, 3.2, 14.0, 12.8, 0.7, c.cyber_fill);
    s.stroke_rect(9.0, 3.2, 14.0, 12.8, 0.7, 1.05, c.cyber);
    s.line(10.2, 10.6, 12.8, 5.4, 1.2, c.fg);
}

fn draw_align_subtitle_to_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Upper video frame viewport + aligned glowing subtitle bar flush underneath
    s.fill_rect(2.2, 2.2, 13.8, 9.4, 0.8, c.panel_fill);
    s.stroke_rect(2.2, 2.2, 13.8, 9.4, 0.8, 1.05, c.fg);
    s.line(8.0, 9.4, 8.0, 11.4, 1.2, c.cyber);
    s.fill_rect(2.8, 11.4, 13.2, 14.0, 0.6, c.cyber_fill);
    s.stroke_rect(2.8, 11.4, 13.2, 14.0, 0.6, 1.1, c.cyber);
}

fn draw_open_audio(s: &mut IconSlot<'_>, c: &IconColors) {
    // Folder backplate + glowing stereo waveform bars inside open audio frame
    s.fill_rect(1.8, 4.4, 14.2, 13.4, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 4.4, 14.2, 13.4, 0.9, 1.05, c.fg);
    s.fill_rect(2.2, 2.6, 7.6, 4.6, 0.6, c.cyber_fill);
    s.stroke_rect(2.2, 2.6, 7.6, 4.6, 0.6, 1.0, c.cyber);
    for (x, h) in [(4.8, 2.6), (7.0, 4.6), (9.2, 3.4), (11.4, 2.2)] {
        s.line(x, 8.9 - h * 0.5, x, 8.9 + h * 0.5, 1.25, c.cyber);
    }
}

fn draw_open_audio_from_video(s: &mut IconSlot<'_>, c: &IconColors) {
    // Upper video reel + downward arrow extracting cyan audio waveform bar
    s.fill_rect(2.0, 2.0, 14.0, 8.4, 0.8, c.panel_fill);
    s.stroke_rect(2.0, 2.0, 14.0, 8.4, 0.8, 1.05, c.fg);
    s.fill_tri([6.4, 3.6], [10.4, 5.2], [6.4, 6.8], c.fg);
    s.line(8.0, 8.6, 8.0, 11.2, 1.15, c.cyber);
    s.line(3.2, 12.6, 12.8, 12.6, 1.0, c.muted);
    for (x, dy) in [(4.6, 1.8), (6.8, 2.6), (9.2, 2.6), (11.4, 1.6)] {
        s.line(x, 12.6 - dy, x, 12.6 + dy, 1.2, c.cyber);
    }
}

fn draw_close_audio(s: &mut IconSlot<'_>, c: &IconColors) {
    // Audio speaker silhouette + crisp error X eject badge
    s.fill_rect(2.0, 6.0, 4.6, 10.0, 0.5, c.panel_fill);
    s.stroke_rect(2.0, 6.0, 4.6, 10.0, 0.5, 1.0, c.fg);
    s.fill_tri([4.6, 6.0], [8.2, 3.2], [8.2, 12.8], c.fg);
    s.fill_tri([4.6, 10.0], [4.6, 6.0], [8.2, 12.8], c.fg);
    s.fill_circle(11.8, 8.0, 3.1, c.err_fill);
    s.stroke_circle(11.8, 8.0, 3.1, 1.0, c.err);
    s.line(10.5, 6.7, 13.1, 9.3, 1.15, c.err);
    s.line(13.1, 6.7, 10.5, 9.3, 1.15, c.err);
}

fn draw_audio_track(s: &mut IconSlot<'_>, c: &IconColors) {
    // Stacked multi-channel timeline strips with highlighted active audio lane
    s.stroke_rect(2.2, 2.6, 13.8, 5.4, 0.6, 1.0, c.muted);
    s.fill_rect(2.2, 6.6, 13.8, 9.8, 0.6, c.cyber_fill);
    s.stroke_rect(2.2, 6.6, 13.8, 9.8, 0.6, 1.15, c.cyber);
    s.line(4.4, 8.2, 11.6, 8.2, 1.2, c.fg);
    s.stroke_rect(2.2, 11.0, 13.8, 13.8, 0.6, 1.0, c.muted);
}

fn draw_blank_audio(s: &mut IconSlot<'_>, c: &IconColors) {
    // Oscilloscope HUD frame with flat zero-amplitude center silence trace
    s.fill_rect(2.0, 3.4, 14.0, 12.6, 0.9, c.panel_fill);
    s.stroke_rect(2.0, 3.4, 14.0, 12.6, 0.9, 1.05, c.fg);
    s.line(3.2, 8.0, 12.8, 8.0, 1.25, c.cyber);
    s.fill_circle(8.0, 8.0, 1.35, c.muted);
}

fn draw_noise_audio(s: &mut IconSlot<'_>, c: &IconColors) {
    // Dense irregular stochastic waveform spikes inside oscilloscope HUD frame
    s.fill_rect(2.0, 3.4, 14.0, 12.6, 0.9, c.panel_fill);
    s.stroke_rect(2.0, 3.4, 14.0, 12.6, 0.9, 1.05, c.fg);
    for (i, &(x, amp)) in [
        (3.8, 3.2),
        (5.5, 1.4),
        (7.2, 3.6),
        (8.9, 2.1),
        (10.6, 3.4),
        (12.2, 1.8),
    ]
    .iter()
    .enumerate()
    {
        let col = if i % 2 == 0 { c.cyber } else { c.warn };
        s.line(x, 8.0 - amp, x, 8.0 + amp, 1.15, col);
    }
}

fn draw_audio_equalizer(s: &mut IconSlot<'_>, c: &IconColors) {
    // Three vertical graphic EQ slider rails with staggered HUD fader caps
    for &(x, knob_y, accent) in &[
        (4.2, 5.6, c.cyber),
        (8.0, 10.2, c.warn),
        (11.8, 6.8, c.cyber),
    ] {
        s.line(x, 2.6, x, 13.4, 1.1, c.muted);
        s.fill_rect(x - 1.6, knob_y - 1.4, x + 1.6, knob_y + 1.4, 0.5, accent);
        s.stroke_rect(x - 1.6, knob_y - 1.4, x + 1.6, knob_y + 1.4, 0.5, 0.9, c.fg);
    }
}

fn draw_speed_up(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin forward chevron triangles + HUD tempo rail
    draw_hud_brackets(s, [1.8, 2.6, 14.2, 13.4], 2.0, 0.9, c.muted);
    s.fill_tri([3.2, 4.4], [8.0, 8.0], [3.2, 11.6], c.fg);
    s.fill_tri([8.0, 4.4], [12.8, 8.0], [8.0, 11.6], c.cyber);
}

fn draw_speed_down(s: &mut IconSlot<'_>, c: &IconColors) {
    // Twin left/decelerating chevrons + warm telemetry frame
    draw_hud_brackets(s, [1.8, 2.6, 14.2, 13.4], 2.0, 0.9, c.muted);
    s.fill_tri([8.0, 4.4], [3.2, 8.0], [8.0, 11.6], c.warn);
    s.fill_tri([12.8, 4.4], [8.0, 8.0], [12.8, 11.6], c.fg);
}

fn draw_automation_manager(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber-HUD module brackets + gear ring + energized orbital hub
    draw_hud_brackets(s, [1.8, 1.8, 14.2, 14.2], 2.4, 1.0, c.muted);
    s.fill_circle(8.0, 8.0, 4.0, c.cyber_fill);
    s.stroke_circle(8.0, 8.0, 3.8, 1.2, c.fg);
    for i in 0..6 {
        #[allow(clippy::cast_precision_loss)]
        let ang = (i as f32) * (PI / 3.0);
        let (sa, ca) = ang.sin_cos();
        s.line(
            8.0 + ca * 4.2,
            8.0 + sa * 4.2,
            8.0 + ca * 5.6,
            8.0 + sa * 5.6,
            1.3,
            c.cyber,
        );
    }
    s.fill_circle(8.0, 8.0, 1.6, c.cyber);
}

fn draw_karaoke_templater(s: &mut IconSlot<'_>, c: &IconColors) {
    // Karaoke spark wand + animated syllable tempo bars
    s.line(3.0, 13.0, 9.8, 6.2, 1.35, c.fg);
    s.line(10.6, 2.2, 10.6, 6.6, 1.05, c.cyber);
    s.line(8.4, 4.4, 12.8, 4.4, 1.05, c.cyber);
    s.line(9.1, 2.9, 12.1, 5.9, 0.85, c.warn);
    s.line(9.1, 5.9, 12.1, 2.9, 0.85, c.warn);
    s.fill_rect(7.8, 11.4, 9.6, 14.0, 0.4, c.cyber);
    s.fill_rect(10.4, 9.8, 12.2, 14.0, 0.4, c.fg);
    s.fill_rect(13.0, 10.6, 14.6, 14.0, 0.4, c.warn);
}

fn draw_template_doctor(s: &mut IconSlot<'_>, c: &IconColors) {
    // Diagnostic shield frame + telemetry medical cross & heartbeat trace
    s.fill_rect(2.4, 2.2, 13.6, 13.8, 2.2, c.panel_fill);
    s.stroke_rect(2.4, 2.2, 13.6, 13.8, 2.2, 1.1, c.fg);
    s.fill_rect(7.0, 4.0, 9.0, 12.0, 0.4, c.cyber);
    s.fill_rect(4.2, 6.8, 11.8, 8.8, 0.4, c.cyber);
    s.line(3.2, 11.6, 6.2, 11.6, 0.9, c.warn);
    s.line(6.2, 11.6, 7.6, 9.4, 0.9, c.warn);
    s.line(7.6, 9.4, 9.0, 12.6, 0.9, c.warn);
    s.line(9.0, 12.6, 12.8, 11.6, 0.9, c.warn);
}

fn draw_clean_tags(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber sweeper beam + clean brace silhouette
    s.line(2.8, 13.2, 9.6, 6.4, 1.3, c.fg);
    s.fill_tri([8.0, 5.0], [11.2, 8.2], [13.8, 3.8], c.cyber);
    s.line(10.0, 2.4, 14.0, 6.4, 1.0, c.fg);
    s.fill_circle(4.2, 4.4, 1.0, c.cyber);
    s.fill_circle(12.2, 11.8, 1.1, c.warn);
    s.line(9.6, 12.8, 14.0, 12.8, 1.0, c.muted);
}

fn draw_select_overlaps(s: &mut IconSlot<'_>, c: &IconColors) {
    // Two overlapping timeline blocks with energized intersection band
    s.fill_rect(1.8, 2.8, 10.6, 9.2, 1.2, c.panel_fill);
    s.stroke_rect(1.8, 2.8, 10.6, 9.2, 1.2, 1.1, c.fg);
    s.fill_rect(5.4, 6.8, 14.2, 13.2, 1.2, c.panel_fill);
    s.stroke_rect(5.4, 6.8, 14.2, 13.2, 1.2, 1.1, c.muted);
    s.fill_rect(5.8, 7.0, 10.2, 9.0, 0.4, c.cyber);
    s.stroke_rect(5.6, 6.9, 10.4, 9.1, 0.4, 0.85, c.warn);
}

fn draw_strip_tags(s: &mut IconSlot<'_>, c: &IconColors) {
    // ASS brace tag `{}` struck through by high-contrast laser cut
    s.arc(5.4, 8.0, 2.4, 4.6, PI * 0.65, PI * 1.35, 1.25, c.fg);
    s.arc(10.6, 8.0, 2.4, 4.6, -PI * 0.35, PI * 0.35, 1.25, c.fg);
    s.line(7.2, 5.0, 8.8, 11.0, 1.0, c.muted);
    s.line(2.2, 13.4, 13.8, 2.6, 1.45, c.err);
    s.fill_circle(13.2, 3.2, 1.1, c.cyber);
}

fn draw_fadeworks(s: &mut IconSlot<'_>, c: &IconColors) {
    // Alpha fade envelope ramp + graduated opacity HUD bars
    draw_hud_brackets(s, [1.8, 2.0, 14.2, 14.0], 2.0, 0.9, c.muted);
    s.fill_rect(3.2, 4.2, 5.6, 12.2, 0.5, c.fg);
    s.fill_rect(6.8, 6.2, 9.2, 12.2, 0.5, c.cyber);
    s.fill_rect(10.4, 9.0, 12.8, 12.2, 0.5, c.cyber_fill);
    s.line(3.2, 4.0, 8.0, 5.8, 1.1, c.warn);
    s.line(8.0, 5.8, 13.0, 10.8, 1.1, c.warn);
}

fn draw_blur_glow(s: &mut IconSlot<'_>, c: &IconColors) {
    // Multi-pass bloom rings around an intense glowing neon node
    s.fill_circle(8.0, 8.0, 6.0, c.cyber_fill);
    s.stroke_circle(8.0, 8.0, 5.6, 0.9, c.muted);
    s.stroke_circle(8.0, 8.0, 3.6, 1.15, c.cyber);
    s.fill_circle(8.0, 8.0, 2.0, c.fg);
    s.fill_circle(8.0, 8.0, 1.0, c.warn);
}

fn draw_motion_tracker(s: &mut IconSlot<'_>, c: &IconColors) {
    // 4-point planar motion quad + optical tracking reticle + path
    draw_hud_brackets(s, [2.0, 2.0, 14.0, 14.0], 2.4, 1.0, c.fg);
    s.stroke_circle(8.0, 8.0, 3.4, 1.05, c.cyber);
    s.line(8.0, 3.2, 8.0, 5.6, 0.9, c.fg);
    s.line(8.0, 10.4, 8.0, 12.8, 0.9, c.fg);
    s.line(3.2, 8.0, 5.6, 8.0, 0.9, c.fg);
    s.line(10.4, 8.0, 12.8, 8.0, 0.9, c.fg);
    s.fill_circle(8.0, 8.0, 1.25, c.warn);
    s.fill_circle(3.0, 3.0, 0.9, c.cyber);
    s.fill_circle(13.0, 13.0, 0.9, c.cyber);
}

fn draw_clip_shape(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clip frame + vector diamond shape control vertices
    s.stroke_rect(2.2, 2.2, 11.4, 11.4, 0.8, 1.1, c.muted);
    s.fill_rect(4.6, 4.6, 13.8, 13.8, 1.0, c.panel_fill);
    s.line(9.2, 4.4, 13.8, 9.2, 1.15, c.fg);
    s.line(13.8, 9.2, 9.2, 13.8, 1.15, c.fg);
    s.line(9.2, 13.8, 4.4, 9.2, 1.15, c.fg);
    s.line(4.4, 9.2, 9.2, 4.4, 1.15, c.fg);
    s.fill_rect(8.2, 3.4, 10.2, 5.4, 0.2, c.cyber);
    s.fill_rect(12.8, 8.2, 14.8, 10.2, 0.2, c.cyber);
    s.fill_rect(3.4, 8.2, 5.4, 10.2, 0.2, c.cyber);
    s.fill_rect(8.2, 12.8, 10.2, 14.8, 0.2, c.warn);
}

fn draw_svg_import(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cubic Bezier spline with tangent handles + ASS node anchors
    s.line(3.2, 4.2, 8.0, 4.2, 0.9, c.muted);
    s.line(8.0, 12.0, 12.8, 12.0, 0.9, c.muted);
    s.arc(4.8, 10.6, 5.6, 6.4, -FRAC_PI_2, 0.0, 1.35, c.fg);
    s.arc(11.4, 5.4, 5.6, 6.4, FRAC_PI_2, PI, 1.35, c.cyber);
    s.fill_rect(2.0, 3.0, 4.4, 5.4, 0.2, c.fg);
    s.fill_rect(11.6, 10.8, 14.0, 13.2, 0.2, c.cyber);
    s.fill_circle(8.0, 4.2, 1.05, c.warn);
    s.fill_circle(8.0, 12.0, 1.05, c.warn);
}

fn draw_spatial_sound(s: &mut IconSlot<'_>, c: &IconColors) {
    // Compact Cyber-HUD headphones with symmetric 3D acoustic wave arcs on both sides
    s.arc(8.0, 8.2, 4.1, 4.6, -PI * 0.96, -PI * 0.04, 1.25, c.fg);
    s.fill_rect(3.0, 7.4, 5.2, 12.4, 0.9, c.cyber_fill);
    s.stroke_rect(3.0, 7.4, 5.2, 12.4, 0.9, 1.0, c.fg);
    s.fill_rect(10.8, 7.4, 13.0, 12.4, 0.9, c.cyber_fill);
    s.stroke_rect(10.8, 7.4, 13.0, 12.4, 0.9, 1.0, c.fg);

    // Inner & outer 3D spatial wave arcs flanking both earcups
    s.arc(
        10.8,
        9.8,
        2.2,
        2.6,
        -FRAC_PI_4 * 1.15,
        FRAC_PI_4 * 1.15,
        0.9,
        c.cyber,
    );
    s.arc(
        11.4,
        9.8,
        3.2,
        3.8,
        -FRAC_PI_4 * 1.1,
        FRAC_PI_4 * 1.1,
        0.85,
        c.muted,
    );
    s.arc(
        5.2,
        9.8,
        2.2,
        2.6,
        PI - FRAC_PI_4 * 1.15,
        PI + FRAC_PI_4 * 1.15,
        0.9,
        c.cyber,
    );
    s.arc(
        4.6,
        9.8,
        3.2,
        3.8,
        PI - FRAC_PI_4 * 1.1,
        PI + FRAC_PI_4 * 1.1,
        0.85,
        c.muted,
    );
}

fn draw_view_mode(s: &mut IconSlot<'_>, c: &IconColors) {
    // 3-pane HUD workspace frame (video + audio + subtitle grid)
    s.fill_rect(2.0, 2.2, 14.0, 13.8, 1.0, c.panel_fill);
    s.stroke_rect(2.0, 2.2, 14.0, 13.8, 1.0, 1.15, c.fg);
    s.fill_rect(2.8, 3.0, 7.6, 8.2, 0.4, c.cyber_fill);
    s.line(8.0, 2.4, 8.0, 8.8, 1.0, c.cyber);
    s.line(2.2, 8.8, 13.8, 8.8, 1.0, c.cyber);
    s.fill_circle(5.2, 5.6, 1.15, c.warn);
}

fn draw_tags_display_mode(s: &mut IconSlot<'_>, c: &IconColors) {
    // Stylized `{ \t }` override tag braces with center diamond tag node
    s.arc(5.4, 5.2, 2.0, 2.6, FRAC_PI_2, PI, 1.25, c.cyber);
    s.arc(5.4, 10.8, 2.0, 2.6, PI, PI * 1.5, 1.25, c.cyber);
    s.line(2.4, 8.0, 3.8, 8.0, 1.25, c.cyber);
    s.arc(10.6, 5.2, 2.0, 2.6, 0.0, FRAC_PI_2, 1.25, c.cyber);
    s.arc(10.6, 10.8, 2.0, 2.6, -FRAC_PI_2, 0.0, 1.25, c.cyber);
    s.line(12.2, 8.0, 13.6, 8.0, 1.25, c.cyber);
    s.line(6.6, 10.4, 9.4, 5.6, 1.2, c.fg);
    s.fill_circle(8.0, 8.0, 1.2, c.warn);
}

fn draw_layout_presets(s: &mut IconSlot<'_>, c: &IconColors) {
    // Dockable asymmetric Cyber-HUD tile modules + save corner badge
    s.fill_rect(2.2, 2.4, 7.4, 7.8, 0.7, c.cyber_fill);
    s.stroke_rect(2.2, 2.4, 7.4, 7.8, 0.7, 1.05, c.cyber);
    s.fill_rect(8.6, 2.4, 13.8, 7.8, 0.7, c.panel_fill);
    s.stroke_rect(8.6, 2.4, 13.8, 7.8, 0.7, 1.05, c.fg);
    s.fill_rect(2.2, 9.0, 13.8, 13.6, 0.7, c.panel_fill);
    s.stroke_rect(2.2, 9.0, 13.8, 13.6, 0.7, 1.05, c.fg);
    s.fill_circle(12.4, 11.3, 1.05, c.warn);
}

fn draw_line_filter(s: &mut IconSlot<'_>, c: &IconColors) {
    // Precision laser funnel + filtered stem
    s.line(2.4, 3.2, 13.6, 3.2, 1.25, c.fg);
    s.line(2.4, 3.2, 6.8, 8.2, 1.15, c.fg);
    s.line(13.6, 3.2, 9.2, 8.2, 1.15, c.fg);
    s.fill_tri([3.6, 3.8], [12.4, 3.8], [8.0, 8.0], c.cyber_fill);
    s.line(6.8, 8.2, 6.8, 13.4, 1.15, c.cyber);
    s.line(9.2, 8.2, 9.2, 12.2, 1.15, c.cyber);
    s.line(6.8, 13.4, 9.2, 12.2, 1.15, c.cyber);
    s.fill_circle(8.0, 5.2, 0.95, c.warn);
}

fn draw_theme_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    // Polarity ring + sunlit core + cyber accent rays
    s.fill_circle(8.0, 8.0, 4.4, c.cyber_fill);
    s.stroke_circle(8.0, 8.0, 4.4, 1.25, c.fg);
    s.arc(8.0, 8.0, 2.6, 2.6, -FRAC_PI_2, FRAC_PI_2, 1.35, c.warn);
    s.line(8.0, 1.8, 8.0, 3.0, 1.1, c.cyber);
    s.line(8.0, 13.0, 8.0, 14.2, 1.1, c.cyber);
    s.line(1.8, 8.0, 3.0, 8.0, 1.1, c.cyber);
    s.line(13.0, 8.0, 14.2, 8.0, 1.1, c.cyber);
}

fn draw_language_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber globe with meridian ellipse & bilingual beacon
    s.fill_circle(8.0, 8.0, 5.6, c.panel_fill);
    s.stroke_circle(8.0, 8.0, 5.6, 1.15, c.fg);
    s.stroke_ellipse(8.0, 8.0, 2.7, 5.5, 1.0, c.cyber);
    s.line(2.8, 6.4, 13.2, 6.4, 0.95, c.muted);
    s.line(2.8, 9.6, 13.2, 9.6, 0.95, c.muted);
    s.fill_circle(11.6, 4.4, 1.25, c.warn);
}

fn draw_command_palette(s: &mut IconSlot<'_>, c: &IconColors) {
    // Command terminal frame with `>_` cyber prompt
    s.fill_rect(2.0, 2.6, 14.0, 13.4, 1.1, c.panel_fill);
    s.stroke_rect(2.0, 2.6, 14.0, 13.4, 1.1, 1.15, c.fg);
    s.line(4.4, 5.8, 7.2, 8.0, 1.3, c.cyber);
    s.line(7.2, 8.0, 4.4, 10.2, 1.3, c.cyber);
    s.line(8.2, 10.4, 11.8, 10.4, 1.35, c.warn);
}

fn draw_hotkeys_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    // Compact HUD keycap deck + highlighted keycap + corner status
    s.fill_rect(1.8, 3.6, 14.2, 12.6, 1.1, c.panel_fill);
    s.stroke_rect(1.8, 3.6, 14.2, 12.6, 1.1, 1.15, c.fg);
    s.fill_rect(3.4, 5.2, 6.0, 7.4, 0.4, c.cyber_fill);
    s.stroke_rect(3.4, 5.2, 6.0, 7.4, 0.4, 0.85, c.cyber);
    s.fill_rect(7.0, 5.2, 9.6, 7.4, 0.4, c.cyber_fill);
    s.fill_rect(10.4, 5.2, 12.6, 7.4, 0.4, c.warn_fill);
    s.line(4.0, 9.8, 12.0, 9.8, 1.5, c.cyber);
}

fn draw_preferences_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    // Precision 6-spoke cyber gear ring + radiant core
    s.fill_circle(8.0, 8.0, 4.4, c.cyber_fill);
    s.stroke_circle(8.0, 8.0, 4.2, 1.35, c.fg);
    s.stroke_circle(8.0, 8.0, 1.9, 1.1, c.cyber);
    for idx in 0u8..6 {
        let ang = f32::from(idx) * (PI / 3.0);
        let (sin_a, cos_a) = ang.sin_cos();
        s.line(
            8.0 + 4.3 * cos_a,
            8.0 + 4.3 * sin_a,
            8.0 + 6.2 * cos_a,
            8.0 + 6.2 * sin_a,
            1.4,
            c.fg,
        );
    }
    s.fill_circle(8.0, 8.0, 1.1, c.warn);
}

fn draw_select_visible(s: &mut IconSlot<'_>, c: &IconColors) {
    // Video frame reticle + visible active row highlight bars
    s.fill_rect(2.0, 3.0, 14.0, 13.0, 1.0, c.panel_fill);
    s.stroke_rect(2.0, 3.0, 14.0, 13.0, 1.0, 1.1, c.fg);
    s.fill_rect(3.6, 5.0, 12.4, 7.6, 0.6, c.cyber_fill);
    s.line(4.2, 6.3, 11.8, 6.3, 1.35, c.cyber);
    s.fill_circle(8.0, 10.2, 1.6, c.emerald);
    s.stroke_ellipse(8.0, 10.2, 3.8, 1.8, 1.0, c.warn);
}

fn draw_sort_arrow(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(3.4, 3.2, 3.4, 12.6, 1.25, c.cyber);
    s.fill_tri([1.6, 10.6], [5.2, 10.6], [3.4, 13.4], c.cyber);
}

fn draw_sort_by_start(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.fill_rect(6.6, 4.0, 13.8, 6.2, 0.5, c.emerald_fill);
    s.line(6.8, 5.1, 12.8, 5.1, 1.35, c.emerald);
    s.line(6.8, 8.6, 13.8, 8.6, 1.15, c.fg);
    s.line(6.8, 11.6, 11.4, 11.6, 1.15, c.muted);
}

fn draw_sort_by_end(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.line(6.8, 4.8, 12.0, 4.8, 1.15, c.muted);
    s.line(6.8, 8.0, 13.6, 8.0, 1.15, c.fg);
    s.fill_rect(6.6, 10.2, 13.8, 12.6, 0.5, c.warn_fill);
    s.line(6.8, 11.4, 13.6, 11.4, 1.35, c.warn);
}

fn draw_sort_by_style(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.fill_rect(7.0, 3.8, 13.6, 8.6, 0.7, c.violet_fill);
    s.stroke_rect(7.0, 3.8, 13.6, 8.6, 0.7, 1.0, c.violet);
    s.line(8.4, 6.2, 12.2, 6.2, 1.2, c.fg);
    s.line(7.0, 11.4, 13.4, 11.4, 1.2, c.warn);
}

fn draw_sort_by_actor(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.fill_circle(10.5, 5.6, 1.8, c.warn);
    s.arc(10.5, 11.8, 3.2, 2.8, PI * 1.05, PI * 1.95, 1.25, c.fg);
}

fn draw_sort_by_effect(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.line(7.2, 11.8, 12.6, 4.4, 1.3, c.fg);
    s.fill_circle(12.6, 4.4, 1.5, c.warn);
    s.line(10.6, 3.2, 13.8, 6.4, 0.9, c.cyber);
    s.fill_circle(8.4, 5.4, 0.9, c.violet);
}

fn draw_sort_by_layer(s: &mut IconSlot<'_>, c: &IconColors) {
    draw_sort_arrow(s, c);
    s.fill_rect(6.8, 4.0, 13.6, 6.2, 0.4, c.cyber_fill);
    s.stroke_rect(6.8, 4.0, 13.6, 6.2, 0.4, 0.9, c.cyber);
    s.line(6.8, 8.4, 13.6, 8.4, 1.2, c.fg);
    s.line(6.8, 11.4, 13.6, 11.4, 1.2, c.emerald);
}

fn draw_second_sub_reference(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.4, 3.0, 13.6, 13.0, 1.0, c.panel_fill);
    s.stroke_rect(2.4, 3.0, 13.6, 13.0, 1.0, 1.05, c.muted);
    s.stroke_circle(8.0, 8.0, 3.0, 1.1, c.cyber);
    s.fill_circle(8.0, 8.0, 1.1, c.cyber);
}

fn draw_second_sub_editable(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.2, 3.0, 12.6, 13.0, 1.0, c.panel_fill);
    s.stroke_rect(2.2, 3.0, 12.6, 13.0, 1.0, 1.05, c.fg);
    s.line(7.0, 11.4, 13.4, 4.2, 1.4, c.warn);
    s.fill_tri([5.8, 12.4], [7.2, 11.6], [6.8, 10.2], c.cyber);
}

fn draw_show_second_column(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 3.0, 14.0, 13.0, 0.9, c.panel_fill);
    s.stroke_rect(2.0, 3.0, 14.0, 13.0, 0.9, 1.05, c.fg);
    s.fill_rect(8.2, 3.8, 13.2, 12.2, 0.4, c.cyber_fill);
    s.line(8.0, 3.2, 8.0, 12.8, 1.15, c.cyber);
}

fn draw_preview_second_on_video(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 3.0, 14.0, 12.8, 1.0, c.panel_fill);
    s.stroke_rect(2.0, 3.0, 14.0, 12.8, 1.0, 1.1, c.fg);
    s.line(4.0, 5.2, 12.0, 5.2, 1.35, c.warn);
    s.line(4.0, 10.6, 12.0, 10.6, 1.35, c.cyber);
}

fn draw_make_times_continuous(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 6.0, 7.2, 10.0, 0.7, c.cyber_fill);
    s.stroke_rect(2.0, 6.0, 7.2, 10.0, 0.7, 1.1, c.cyber);
    s.fill_rect(8.8, 6.0, 14.0, 10.0, 0.7, c.emerald_fill);
    s.stroke_rect(8.8, 6.0, 14.0, 10.0, 0.7, 1.1, c.emerald);
    s.line(6.4, 8.0, 9.6, 8.0, 1.4, c.warn);
}

fn draw_continuous_change_start(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 6.0, 6.6, 10.0, 0.6, c.panel_fill);
    s.stroke_rect(2.0, 6.0, 6.6, 10.0, 0.6, 1.0, c.muted);
    s.fill_rect(8.0, 5.6, 14.0, 10.4, 0.6, c.emerald_fill);
    s.stroke_rect(8.0, 5.6, 14.0, 10.4, 0.6, 1.15, c.emerald);
    s.fill_tri([8.0, 4.0], [5.4, 8.0], [8.0, 12.0], c.warn);
}

fn draw_continuous_change_end(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 5.6, 8.0, 10.4, 0.6, c.cyber_fill);
    s.stroke_rect(2.0, 5.6, 8.0, 10.4, 0.6, 1.15, c.cyber);
    s.fill_rect(9.4, 6.0, 14.0, 10.0, 0.6, c.panel_fill);
    s.stroke_rect(9.4, 6.0, 14.0, 10.0, 0.6, 1.0, c.muted);
    s.fill_tri([8.0, 4.0], [10.6, 8.0], [8.0, 12.0], c.warn);
}

fn draw_jump_to_start(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(3.4, 3.6, 3.4, 12.4, 1.6, c.warn);
    s.fill_tri([12.8, 3.8], [5.2, 8.0], [12.8, 12.2], c.cyber);
}

fn draw_jump_to_end(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_tri([3.2, 3.8], [10.8, 8.0], [3.2, 12.2], c.cyber);
    s.line(12.6, 3.6, 12.6, 12.4, 1.6, c.warn);
}

fn draw_close_timecodes(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_circle(6.8, 8.0, 4.4, 1.1, c.fg);
    s.line(6.8, 8.0, 6.8, 5.2, 1.1, c.cyber);
    s.line(10.0, 10.0, 14.0, 14.0, 1.45, c.err);
    s.line(14.0, 10.0, 10.0, 14.0, 1.45, c.err);
}

fn draw_close_keyframes(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_tri([7.2, 3.2], [11.2, 7.6], [7.2, 12.0], c.cyber_fill);
    s.fill_tri([7.2, 3.2], [3.2, 7.6], [7.2, 12.0], c.fg);
    s.line(10.2, 10.2, 14.2, 14.2, 1.45, c.err);
    s.line(14.2, 10.2, 10.2, 14.2, 1.45, c.err);
}

fn draw_aspect_default(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.4, 4.0, 13.6, 12.0, 0.8, c.panel_fill);
    s.stroke_rect(2.4, 4.0, 13.6, 12.0, 0.8, 1.15, c.fg);
    s.fill_circle(8.0, 8.0, 1.5, c.cyber);
}

fn draw_aspect_4x3(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(3.0, 3.2, 13.0, 12.8, 0.7, c.cyber_fill);
    s.stroke_rect(3.0, 3.2, 13.0, 12.8, 0.7, 1.2, c.cyber);
    s.line(5.2, 8.0, 10.8, 8.0, 1.1, c.fg);
}

fn draw_aspect_16x9(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(1.8, 4.6, 14.2, 11.4, 0.7, c.emerald_fill);
    s.stroke_rect(1.8, 4.6, 14.2, 11.4, 0.7, 1.2, c.emerald);
    s.line(4.4, 8.0, 11.6, 8.0, 1.1, c.fg);
}

fn draw_aspect_cinematic(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(1.6, 5.4, 14.4, 10.6, 0.6, c.warn_fill);
    s.stroke_rect(1.6, 5.4, 14.4, 10.6, 0.6, 1.2, c.warn);
    s.line(2.2, 3.4, 13.8, 3.4, 1.0, c.muted);
    s.line(2.2, 12.6, 13.8, 12.6, 1.0, c.muted);
}

fn draw_aspect_custom(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.4, 4.0, 13.6, 12.0, 0.8, c.violet_fill);
    s.stroke_rect(2.4, 4.0, 13.6, 12.0, 0.8, 1.1, c.violet);
    s.line(8.0, 5.6, 8.0, 10.4, 1.2, c.fg);
    s.line(5.6, 8.0, 10.4, 8.0, 1.2, c.fg);
}

fn draw_reset_video_pan(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.2, 3.0, 13.8, 13.0, 0.9, 1.05, c.muted);
    s.line(8.0, 4.2, 8.0, 11.8, 1.15, c.cyber);
    s.line(4.2, 8.0, 11.8, 8.0, 1.15, c.cyber);
    s.fill_circle(8.0, 8.0, 1.7, c.warn);
}

fn draw_hdr_auto(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(8.0, 8.0, 4.4, c.cyber_fill);
    s.stroke_circle(8.0, 8.0, 4.4, 1.2, c.cyber);
    s.fill_tri([8.0, 4.8], [5.8, 10.8], [10.2, 10.8], c.fg);
}

fn draw_hdr_passthrough(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(8.0, 8.0, 3.6, c.warn);
    for idx in 0u8..8 {
        let a = f32::from(idx) * FRAC_PI_4;
        let (sa, ca) = a.sin_cos();
        s.line(
            8.0 + 4.4 * ca,
            8.0 + 4.4 * sa,
            8.0 + 6.4 * ca,
            8.0 + 6.4 * sa,
            1.15,
            c.warn,
        );
    }
}

fn draw_hdr_tone_map(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.2, 3.0, 13.8, 13.0, 0.9, 1.1, c.fg);
    s.arc(8.0, 12.0, 4.8, 6.2, -PI, -0.05, 1.35, c.emerald);
    s.fill_circle(11.6, 5.6, 1.3, c.warn);
}

fn draw_deinterlace_auto(s: &mut IconSlot<'_>, c: &IconColors) {
    for y in [4.0, 6.6, 9.2, 11.8] {
        s.line(2.6, y, 13.4, y, 1.15, c.cyber);
    }
    s.fill_circle(12.2, 11.8, 2.0, c.emerald);
}

fn draw_deinterlace_tff(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(2.6, 4.0, 13.4, 4.0, 1.5, c.warn);
    s.line(2.6, 6.8, 13.4, 6.8, 1.0, c.muted);
    s.line(2.6, 9.6, 13.4, 9.6, 1.35, c.cyber);
    s.line(2.6, 12.4, 13.4, 12.4, 1.0, c.muted);
}

fn draw_deinterlace_bff(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(2.6, 4.0, 13.4, 4.0, 1.0, c.muted);
    s.line(2.6, 6.8, 13.4, 6.8, 1.35, c.cyber);
    s.line(2.6, 9.6, 13.4, 9.6, 1.0, c.muted);
    s.line(2.6, 12.4, 13.4, 12.4, 1.5, c.warn);
}

fn draw_deinterlace_off(s: &mut IconSlot<'_>, c: &IconColors) {
    for y in [4.2, 8.0, 11.8] {
        s.line(2.6, y, 13.4, y, 1.1, c.muted);
    }
    s.line(3.2, 13.0, 12.8, 3.0, 1.4, c.err);
}

fn draw_scene_detection(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 3.2, 14.0, 12.8, 0.9, c.panel_fill);
    s.stroke_rect(2.0, 3.2, 14.0, 12.8, 0.9, 1.1, c.fg);
    s.line(8.0, 2.2, 8.0, 13.8, 1.3, c.warn);
    s.fill_tri([3.2, 6.0], [6.4, 8.0], [3.2, 10.0], c.cyber);
    s.fill_tri([12.8, 6.0], [9.6, 8.0], [12.8, 10.0], c.emerald);
}

fn draw_save_audio_clip(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(3.0, 6.2, 3.0, 9.8, 1.2, c.cyber);
    s.line(5.6, 4.0, 5.6, 11.6, 1.2, c.cyber);
    s.line(8.2, 3.0, 8.2, 12.2, 1.3, c.fg);
    s.line(11.6, 6.0, 11.6, 12.8, 1.4, c.emerald);
    s.fill_tri([9.4, 11.0], [13.8, 11.0], [11.6, 14.0], c.emerald);
}

fn draw_spatial_auto(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(5.0, 8.0, 2.0, c.cyber);
    s.arc(5.4, 8.0, 4.2, 4.2, -1.0, 1.0, 1.2, c.emerald);
    s.arc(5.4, 8.0, 6.6, 6.6, -0.9, 0.9, 1.2, c.warn);
}

fn draw_spatial_system(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.2, 3.2, 13.8, 10.8, 0.9, c.panel_fill);
    s.stroke_rect(2.2, 3.2, 13.8, 10.8, 0.9, 1.1, c.fg);
    s.line(5.4, 13.0, 10.6, 13.0, 1.3, c.fg);
    s.arc(8.0, 7.2, 2.6, 2.6, -1.2, 1.2, 1.25, c.cyber);
}

fn draw_spatial_hlouis(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_circle(8.0, 8.0, 5.4, 1.15, c.violet);
    s.arc(8.0, 8.0, 3.0, 3.0, -FRAC_PI_2, FRAC_PI_2, 1.25, c.cyber);
    s.fill_circle(8.0, 8.0, 1.4, c.warn);
}

fn draw_spatial_off(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_tri([3.0, 6.2], [6.8, 3.6], [6.8, 12.4], c.muted);
    s.line(9.2, 5.6, 13.6, 10.4, 1.45, c.err);
    s.line(13.6, 5.6, 9.2, 10.4, 1.45, c.err);
}

fn draw_reset_playback_speed(s: &mut IconSlot<'_>, c: &IconColors) {
    s.arc(8.0, 8.2, 4.8, 4.8, -PI * 0.85, PI * 0.75, 1.25, c.fg);
    s.fill_tri([3.0, 5.2], [5.8, 3.4], [5.6, 7.0], c.cyber);
    s.line(8.0, 5.8, 8.0, 10.6, 1.35, c.warn);
}

fn draw_reload_autoload(s: &mut IconSlot<'_>, c: &IconColors) {
    s.arc(8.0, 8.0, 5.0, 5.0, -2.5, 0.7, 1.35, c.cyber);
    s.arc(8.0, 8.0, 5.0, 5.0, 0.65, 3.8, 1.35, c.emerald);
    s.fill_tri([11.2, 3.0], [13.8, 6.2], [9.8, 6.4], c.warn);
}

fn draw_auto_leadin(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(6.4, 4.6, 13.8, 11.4, 0.8, c.cyber_fill);
    s.stroke_rect(6.4, 4.6, 13.8, 11.4, 0.8, 1.15, c.cyber);
    s.line(2.2, 8.0, 5.8, 8.0, 1.4, c.emerald);
    s.fill_tri([4.4, 5.6], [7.2, 8.0], [4.4, 10.4], c.warn);
}

fn draw_macro_folder(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 4.6, 14.0, 12.6, 1.0, c.warn_fill);
    s.stroke_rect(2.0, 4.6, 14.0, 12.6, 1.0, 1.15, c.fg);
    s.fill_rect(2.0, 3.2, 7.6, 5.2, 0.6, c.warn);
    s.fill_circle(11.0, 8.8, 1.5, c.cyber);
}

fn draw_run_macro(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_tri([3.8, 3.2], [12.8, 8.0], [3.8, 12.8], c.emerald_fill);
    s.line(3.8, 3.2, 12.8, 8.0, 1.25, c.emerald);
    s.line(12.8, 8.0, 3.8, 12.8, 1.25, c.emerald);
    s.line(3.8, 3.2, 3.8, 12.8, 1.25, c.fg);
}

fn draw_theme_system(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.0, 2.8, 14.0, 11.2, 0.9, c.panel_fill);
    s.stroke_rect(2.0, 2.8, 14.0, 11.2, 0.9, 1.1, c.fg);
    s.fill_rect(2.8, 3.6, 8.0, 10.4, 0.4, c.cyber_fill);
    s.line(5.2, 13.2, 10.8, 13.2, 1.3, c.muted);
}

fn draw_theme_light(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(8.0, 8.0, 3.4, c.warn);
    for idx in 0u8..8 {
        let a = f32::from(idx) * FRAC_PI_4;
        let (sa, ca) = a.sin_cos();
        s.line(
            8.0 + 4.5 * ca,
            8.0 + 4.5 * sa,
            8.0 + 6.3 * ca,
            8.0 + 6.3 * sa,
            1.15,
            c.warn,
        );
    }
}

fn draw_theme_dark(s: &mut IconSlot<'_>, c: &IconColors) {
    s.arc(8.4, 8.0, 4.6, 4.6, 0.65, 5.25, 1.6, c.violet);
    s.fill_circle(12.2, 4.2, 1.1, c.cyber);
    s.fill_circle(4.2, 11.8, 0.9, c.warn);
}

fn draw_theme_aqua(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(8.0, 9.6, 3.6, c.cyber_fill);
    s.stroke_circle(8.0, 9.6, 3.6, 1.2, c.cyber);
    s.fill_tri([8.0, 2.4], [5.0, 8.6], [11.0, 8.6], c.blue);
}

fn draw_eye_comfort(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_ellipse(8.0, 8.0, 5.8, 3.2, 1.15, c.warn);
    s.fill_circle(8.0, 8.0, 2.1, c.emerald);
    s.fill_circle(8.0, 8.0, 0.85, c.fg);
}

#[inline]
fn flag_royal_blue(palette: &Palette) -> Color32 {
    let src = palette.syntax_tag_name;
    let is_dark =
        u16::from(palette.menu_bg.r) + u16::from(palette.menu_bg.g) + u16::from(palette.menu_bg.b)
            < 384;
    if is_dark {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Color32::from_rgb(
            (f32::from(src.r) * 0.28).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.g) * 0.44).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.b) * 0.72).round().clamp(0.0, 255.0) as u8,
        )
    } else {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Color32::from_rgb(
            (f32::from(src.r) * 0.85).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.g) * 0.72).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.b) * 0.96).round().clamp(0.0, 255.0) as u8,
        )
    }
}

#[inline]
fn flag_crimson_red(palette: &Palette) -> Color32 {
    let src = palette.error;
    if src.g > 72 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Color32::from_rgb(
            (f32::from(src.r) * 0.86).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.g) * 0.28).round().clamp(0.0, 255.0) as u8,
            (f32::from(src.b) * 0.30).round().clamp(0.0, 255.0) as u8,
        )
    } else {
        Color32::from_rgb(src.r, src.g, src.b)
    }
}

#[inline]
fn flag_warm_white(palette: &Palette) -> Color32 {
    let w = palette.audio_play_cursor;
    Color32::from_rgb(w.r, w.g, w.b)
}

#[inline]
fn flag_golden_star(palette: &Palette) -> Color32 {
    let g = palette.audio_video_marker;
    Color32::from_rgb(g.r, g.g, g.b)
}

fn draw_language_english(s: &mut IconSlot<'_>, c: &IconColors, palette: &Palette) {
    let royal_blue = flag_royal_blue(palette);
    let crimson = flag_crimson_red(palette);
    let white = flag_warm_white(palette);

    // Royal-blue Cyber-HUD Union-Jack flag card.
    s.fill_rect(1.4, 3.0, 14.6, 13.0, 1.2, royal_blue);
    // White & crimson St Andrew / St Patrick diagonal saltires kept inside rounded card bounds.
    s.line(2.6, 4.1, 13.4, 11.9, 1.8, white);
    s.line(2.6, 11.9, 13.4, 4.1, 1.8, white);
    s.line(2.6, 4.1, 13.4, 11.9, 0.8, crimson);
    s.line(2.6, 11.9, 13.4, 4.1, 0.8, crimson);
    // White & crimson St George's cross.
    s.fill_rect(1.7, 6.45, 14.3, 9.55, 0.0, white);
    s.fill_rect(6.45, 3.2, 9.55, 12.8, 0.0, white);
    s.fill_rect(1.7, 7.15, 14.3, 8.85, 0.0, crimson);
    s.fill_rect(7.15, 3.2, 8.85, 12.8, 0.0, crimson);
    // Crisp outer Cyber-HUD frame border.
    s.stroke_rect(1.4, 3.0, 14.6, 13.0, 1.2, 1.0, c.fg);
}

fn draw_language_vietnamese(s: &mut IconSlot<'_>, c: &IconColors, palette: &Palette) {
    let crimson = flag_crimson_red(palette);
    let gold = flag_golden_star(palette);

    // Vivid crimson-red Cyber-HUD flag card with seamless centered 5-point golden star.
    s.fill_rect(1.4, 3.0, 14.6, 13.0, 1.2, crimson);
    s.fill_star(8.0, 8.0, 3.65, 3.65 * 0.381_966, gold);
    s.stroke_rect(1.4, 3.0, 14.6, 13.0, 1.2, 1.0, c.fg);
}

fn draw_layout_classic(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.6, 14.0, 13.4, 0.8, 1.1, c.fg);
    s.fill_rect(2.6, 3.2, 7.6, 7.8, 0.3, c.cyber_fill);
    s.fill_rect(8.4, 3.2, 13.4, 7.8, 0.3, c.emerald_fill);
    s.line(2.0, 8.2, 14.0, 8.2, 1.0, c.fg);
    s.line(8.0, 2.6, 8.0, 8.2, 1.0, c.fg);
}

fn draw_layout_timing(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.6, 14.0, 13.4, 0.8, 1.1, c.fg);
    s.fill_rect(2.6, 3.2, 13.4, 8.4, 0.4, c.emerald_fill);
    s.line(3.6, 5.8, 12.4, 5.8, 1.4, c.emerald);
    s.line(2.0, 9.0, 14.0, 9.0, 1.0, c.fg);
}

fn draw_layout_typesetting(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.6, 14.0, 13.4, 0.8, 1.1, c.fg);
    s.fill_rect(2.6, 3.2, 9.4, 12.8, 0.4, c.violet_fill);
    s.line(10.0, 2.6, 10.0, 13.4, 1.05, c.fg);
    s.fill_circle(6.0, 8.0, 1.6, c.warn);
}

fn draw_layout_custom(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.6, 14.0, 13.4, 0.8, 1.1, c.fg);
    s.line(8.0, 5.0, 8.0, 11.0, 1.35, c.cyber);
    s.line(5.0, 8.0, 11.0, 8.0, 1.35, c.warn);
}

fn draw_view_mode_full(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.8, 14.0, 13.2, 0.8, 1.1, c.fg);
    s.fill_rect(2.8, 3.6, 7.6, 7.6, 0.4, c.cyber_fill);
    s.fill_rect(8.4, 3.6, 13.2, 7.6, 0.4, c.emerald_fill);
    s.fill_rect(2.8, 8.4, 13.2, 12.4, 0.4, c.warn_fill);
}

fn draw_view_mode_video_subs(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.8, 14.0, 13.2, 0.8, 1.1, c.fg);
    s.fill_rect(2.8, 3.6, 13.2, 7.8, 0.4, c.cyber_fill);
    s.line(3.4, 10.4, 12.6, 10.4, 1.2, c.fg);
}

fn draw_view_mode_audio_subs(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.8, 14.0, 13.2, 0.8, 1.1, c.fg);
    s.fill_rect(2.8, 3.6, 13.2, 7.8, 0.4, c.emerald_fill);
    s.line(3.6, 5.7, 12.4, 5.7, 1.3, c.emerald);
    s.line(3.4, 10.6, 12.6, 10.6, 1.2, c.fg);
}

fn draw_view_mode_subs_only(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 2.8, 14.0, 13.2, 0.8, 1.1, c.fg);
    for y in [5.4, 8.0, 10.6] {
        s.line(3.6, y, 12.4, y, 1.3, c.cyber);
    }
}

fn draw_tags_show(s: &mut IconSlot<'_>, c: &IconColors) {
    // Crisp `{ \ }` curly braces with full tag backslash (`Show Tags`).
    s.fill_rect(1.8, 2.6, 14.2, 13.4, 2.0, c.cyber_fill);
    s.stroke_rect(1.8, 2.6, 14.2, 13.4, 2.0, 0.9, c.cyber);
    // Left brace `{`
    s.line(5.8, 4.4, 4.5, 5.1, 1.35, c.fg);
    s.line(4.5, 5.1, 4.5, 7.1, 1.35, c.fg);
    s.line(4.5, 7.1, 3.4, 8.0, 1.35, c.fg);
    s.line(3.4, 8.0, 4.5, 8.9, 1.35, c.fg);
    s.line(4.5, 8.9, 4.5, 10.9, 1.35, c.fg);
    s.line(4.5, 10.9, 5.8, 11.6, 1.35, c.fg);
    // Inner ASS tag backslash `\`
    s.line(6.7, 5.0, 9.3, 11.0, 1.45, c.cyber);
    // Right brace `}`
    s.line(10.2, 4.4, 11.5, 5.1, 1.35, c.fg);
    s.line(11.5, 5.1, 11.5, 7.1, 1.35, c.fg);
    s.line(11.5, 7.1, 12.6, 8.0, 1.35, c.fg);
    s.line(12.6, 8.0, 11.5, 8.9, 1.35, c.fg);
    s.line(11.5, 8.9, 11.5, 10.9, 1.35, c.fg);
    s.line(11.5, 10.9, 10.2, 11.6, 1.35, c.fg);
}

fn draw_tags_simplify(s: &mut IconSlot<'_>, c: &IconColors) {
    // Simplified override tag badge: bold Aegisub-style marker `○` + inner star/dot.
    s.fill_circle(8.0, 8.0, 4.4, c.warn_fill);
    s.stroke_circle(8.0, 8.0, 4.4, 1.4, c.warn);
    s.fill_circle(8.0, 8.0, 1.45, c.warn);
    s.line(1.8, 8.0, 3.2, 8.0, 1.25, c.cyber);
    s.line(12.8, 8.0, 14.2, 8.0, 1.25, c.cyber);
}

fn draw_tags_hide(s: &mut IconSlot<'_>, c: &IconColors) {
    // Hidden tags: dimmed `{ }` braces crossed by a bold red diagonal slash.
    // Left brace `{`
    s.line(5.8, 4.4, 4.5, 5.1, 1.2, c.muted);
    s.line(4.5, 5.1, 4.5, 7.1, 1.2, c.muted);
    s.line(4.5, 7.1, 3.4, 8.0, 1.2, c.muted);
    s.line(3.4, 8.0, 4.5, 8.9, 1.2, c.muted);
    s.line(4.5, 8.9, 4.5, 10.9, 1.2, c.muted);
    s.line(4.5, 10.9, 5.8, 11.6, 1.2, c.muted);
    // Right brace `}`
    s.line(10.2, 4.4, 11.5, 5.1, 1.2, c.muted);
    s.line(11.5, 5.1, 11.5, 7.1, 1.2, c.muted);
    s.line(11.5, 7.1, 12.6, 8.0, 1.2, c.muted);
    s.line(12.6, 8.0, 11.5, 8.9, 1.2, c.muted);
    s.line(11.5, 8.9, 11.5, 10.9, 1.2, c.muted);
    s.line(11.5, 10.9, 10.2, 11.6, 1.2, c.muted);
    // Bold red hide slash
    s.line(2.8, 13.0, 13.2, 3.0, 1.65, c.err);
}

fn draw_show_main_toolbar(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_rect(2.0, 3.0, 14.0, 13.0, 0.9, 1.1, c.fg);
    s.fill_rect(2.6, 3.6, 13.4, 7.0, 0.4, c.cyber_fill);
    s.fill_circle(4.4, 5.3, 1.0, c.cyber);
    s.fill_circle(8.0, 5.3, 1.0, c.emerald);
    s.fill_circle(11.6, 5.3, 1.0, c.warn);
}

fn draw_filter_all(s: &mut IconSlot<'_>, c: &IconColors) {
    s.line(2.8, 4.6, 13.2, 4.6, 1.3, c.fg);
    s.line(2.8, 8.0, 13.2, 8.0, 1.3, c.cyber);
    s.line(2.8, 11.4, 13.2, 11.4, 1.3, c.emerald);
}

fn draw_filter_dialogue(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.2, 3.4, 13.8, 10.6, 1.2, c.cyber_fill);
    s.stroke_rect(2.2, 3.4, 13.8, 10.6, 1.2, 1.15, c.cyber);
    s.fill_tri([5.0, 10.6], [4.2, 13.6], [8.2, 10.6], c.cyber);
    s.line(4.4, 6.2, 11.6, 6.2, 1.15, c.fg);
    s.line(4.4, 8.4, 9.6, 8.4, 1.15, c.fg);
}

fn draw_filter_karaoke(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(5.0, 11.4, 1.9, c.violet);
    s.fill_circle(11.4, 10.2, 1.9, c.warn);
    s.line(6.7, 11.4, 6.7, 3.8, 1.25, c.fg);
    s.line(13.1, 10.2, 13.1, 2.8, 1.25, c.fg);
    s.line(6.7, 3.8, 13.1, 2.8, 1.45, c.cyber);
}

fn draw_help_topics(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.6, 2.6, 13.4, 13.4, 1.1, c.cyber_fill);
    s.stroke_rect(2.6, 2.6, 13.4, 13.4, 1.1, 1.15, c.cyber);
    s.arc(8.0, 6.4, 2.1, 2.0, -PI * 0.9, PI * 0.35, 1.3, c.fg);
    s.line(8.0, 8.2, 8.0, 9.6, 1.3, c.fg);
    s.fill_circle(8.0, 11.6, 1.0, c.warn);
}

fn draw_help_overview(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.4, 3.4, 7.8, 12.6, 0.7, c.panel_fill);
    s.stroke_rect(2.4, 3.4, 7.8, 12.6, 0.7, 1.05, c.fg);
    s.fill_rect(8.2, 3.4, 13.6, 12.6, 0.7, c.cyber_fill);
    s.stroke_rect(8.2, 3.4, 13.6, 12.6, 0.7, 1.05, c.cyber);
    s.line(3.8, 6.4, 6.6, 6.4, 1.1, c.muted);
    s.line(9.6, 6.4, 12.2, 6.4, 1.1, c.fg);
}

fn draw_event_log(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_rect(2.2, 2.6, 13.8, 13.4, 1.0, c.panel_fill);
    s.stroke_rect(2.2, 2.6, 13.8, 13.4, 1.0, 1.1, c.fg);
    s.line(4.2, 5.4, 11.8, 5.4, 1.15, c.cyber);
    s.line(4.2, 8.0, 11.8, 8.0, 1.15, c.emerald);
    s.line(4.2, 10.6, 10.2, 10.6, 1.15, c.warn);
}

fn draw_check_updates(s: &mut IconSlot<'_>, c: &IconColors) {
    s.stroke_circle(8.0, 8.0, 5.4, 1.2, c.emerald);
    s.line(8.0, 11.2, 8.0, 4.8, 1.4, c.fg);
    s.fill_tri([5.0, 7.2], [8.0, 3.8], [11.0, 7.2], c.cyber);
}

fn draw_about_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    s.fill_circle(8.0, 8.0, 5.4, c.blue_fill);
    s.stroke_circle(8.0, 8.0, 5.4, 1.2, c.blue);
    s.fill_circle(8.0, 4.9, 1.05, c.warn);
    s.line(8.0, 7.2, 8.0, 11.8, 1.55, c.fg);
}

fn draw_save_snapshot(s: &mut IconSlot<'_>, c: &IconColors) {
    // Camera frame with top shutter prism + subtitle bar along lower frame (W18-UI-12).
    s.fill_rect(5.4, 1.8, 10.6, 3.6, 0.5, c.cyber_fill);
    s.stroke_rect(5.4, 1.8, 10.6, 3.6, 0.5, 1.0, c.cyber);
    s.fill_rect(1.8, 3.4, 14.2, 13.0, 1.0, c.panel_fill);
    s.stroke_rect(1.8, 3.4, 14.2, 13.0, 1.0, 1.15, c.fg);
    s.fill_circle(8.0, 7.3, 2.25, c.cyber_fill);
    s.stroke_circle(8.0, 7.3, 2.25, 1.1, c.cyber);
    s.fill_circle(8.0, 7.3, 0.85, c.fg);
    // Bright subtitle bar at bottom of captured frame.
    s.fill_rect(3.4, 10.7, 12.6, 12.1, 0.4, c.warn);
}

fn draw_save_raw_frame(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clean raw video viewfinder frame without subtitle bar (W18-UI-12).
    s.fill_rect(1.8, 2.8, 14.2, 13.2, 0.9, c.panel_fill);
    s.stroke_rect(1.8, 2.8, 14.2, 13.2, 0.9, 1.15, c.fg);
    draw_hud_brackets(s, [3.4, 4.4, 12.6, 11.6], 2.0, 1.05, c.cyber);
    s.stroke_circle(8.0, 8.0, 2.15, 1.15, c.emerald);
    s.fill_circle(8.0, 8.0, 0.85, c.emerald);
}

fn draw_insert_smart_timing(s: &mut IconSlot<'_>, c: &IconColors) {
    // Waveform/VAD bars + timing spark + insert arrow (W18-UI-13).
    s.line(2.6, 6.8, 2.6, 9.2, 1.15, c.muted);
    s.line(5.0, 4.4, 5.0, 10.4, 1.25, c.cyber);
    s.line(7.4, 2.8, 7.4, 10.8, 1.35, c.emerald);
    s.line(9.8, 5.2, 9.8, 9.4, 1.2, c.cyber);
    s.fill_circle(12.4, 4.6, 1.35, c.warn);
    s.line(7.8, 12.6, 12.6, 12.6, 1.35, c.emerald);
    s.fill_tri([11.0, 10.4], [14.4, 12.6], [11.0, 14.8], c.emerald);
}

fn draw_duplicate_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Layered twin subtitle sheets with emerald '+' badge (W18-UI-13).
    s.fill_rect(2.0, 2.0, 10.2, 10.8, 0.8, c.panel_fill);
    s.stroke_rect(2.0, 2.0, 10.2, 10.8, 0.8, 1.0, c.muted);
    s.line(3.6, 4.8, 8.4, 4.8, 1.0, c.muted);
    s.fill_rect(4.6, 4.6, 13.0, 13.4, 0.8, c.cyber_fill);
    s.stroke_rect(4.6, 4.6, 13.0, 13.4, 0.8, 1.1, c.fg);
    s.line(6.2, 7.4, 11.2, 7.4, 1.15, c.cyber);
    s.fill_circle(12.2, 12.2, 2.7, c.emerald_fill);
    s.stroke_circle(12.2, 12.2, 2.6, 1.0, c.emerald);
    s.line(12.2, 10.6, 12.2, 13.8, 1.15, c.emerald);
    s.line(10.6, 12.2, 13.8, 12.2, 1.15, c.emerald);
}

fn draw_swap_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Crisp opposing up/down Cyber-HUD arrows (W18-UI-13).
    s.line(5.0, 13.0, 5.0, 5.2, 1.45, c.cyber);
    s.fill_tri([5.0, 2.4], [2.4, 6.2], [7.6, 6.2], c.cyber);
    s.fill_circle(5.0, 13.4, 0.9, c.fg);
    s.line(11.0, 3.0, 11.0, 10.8, 1.45, c.warn);
    s.fill_tri([11.0, 13.6], [8.4, 9.8], [13.6, 9.8], c.warn);
    s.fill_circle(11.0, 2.6, 0.9, c.fg);
}

fn draw_folding_icon(s: &mut IconSlot<'_>, c: &IconColors) {
    // Bracketed fold group card with chevron (W18-UI-13).
    s.line(3.0, 2.6, 3.0, 13.4, 1.3, c.cyber);
    s.line(3.0, 2.6, 5.2, 2.6, 1.15, c.cyber);
    s.line(3.0, 13.4, 5.2, 13.4, 1.15, c.cyber);
    s.fill_rect(6.0, 2.8, 13.8, 6.2, 0.6, c.cyber_fill);
    s.stroke_rect(6.0, 2.8, 13.8, 6.2, 0.6, 1.0, c.cyber);
    s.fill_tri([7.9, 3.9], [11.9, 3.9], [9.9, 5.5], c.warn);
    s.line(6.4, 9.0, 13.4, 9.0, 1.25, c.fg);
    s.line(6.4, 12.2, 11.8, 12.2, 1.25, c.muted);
}

fn draw_quick_filter(s: &mut IconSlot<'_>, c: &IconColors) {
    // Cyber-HUD funnel + search spark (W18-UI-13).
    s.fill_tri([2.2, 3.0], [13.8, 3.0], [8.0, 9.4], c.cyber_fill);
    s.line(2.2, 3.0, 13.8, 3.0, 1.2, c.fg);
    s.line(2.2, 3.0, 6.8, 8.4, 1.15, c.fg);
    s.line(13.8, 3.0, 9.2, 8.4, 1.15, c.fg);
    s.fill_rect(6.8, 8.4, 9.2, 13.4, 0.3, c.cyber_fill);
    s.line(6.8, 8.4, 6.8, 13.4, 1.15, c.cyber);
    s.line(9.2, 8.4, 9.2, 12.0, 1.15, c.cyber);
    s.line(6.8, 13.4, 9.2, 12.0, 1.15, c.cyber);
    s.fill_circle(12.2, 11.4, 1.3, c.warn);
    s.line(12.2, 9.3, 12.2, 13.5, 0.9, c.warn);
    s.line(10.1, 11.4, 14.3, 11.4, 0.9, c.warn);
}

fn draw_cut_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Precision cyber scissors (W18-UI-13).
    s.stroke_circle(4.6, 11.8, 2.15, 1.2, c.cyber);
    s.stroke_circle(11.4, 11.8, 2.15, 1.2, c.cyber);
    s.line(6.0, 10.0, 12.2, 2.4, 1.35, c.fg);
    s.line(10.0, 10.0, 3.8, 2.4, 1.35, c.fg);
    s.fill_circle(8.0, 7.6, 1.2, c.warn);
}

fn draw_copy_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Overlapping twin subtitle sheets (W18-UI-13).
    s.fill_rect(2.2, 2.0, 10.6, 11.2, 0.8, c.panel_fill);
    s.stroke_rect(2.2, 2.0, 10.6, 11.2, 0.8, 1.05, c.muted);
    draw_chamfer_sheet(
        s,
        [5.4, 4.8, 13.8, 14.0],
        2.4,
        c.cyber_fill,
        c.fg,
        c.cyber_fill,
    );
    s.line(7.2, 8.2, 12.0, 8.2, 1.15, c.cyber);
    s.line(7.2, 10.8, 11.2, 10.8, 1.15, c.fg);
}

fn draw_paste_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Clipboard with downward insert arrow (W18-UI-13).
    s.fill_rect(2.6, 3.2, 13.4, 14.2, 1.0, c.panel_fill);
    s.stroke_rect(2.6, 3.2, 13.4, 14.2, 1.0, 1.15, c.fg);
    s.fill_rect(5.6, 1.8, 10.4, 4.0, 0.5, c.warn_fill);
    s.stroke_rect(5.6, 1.8, 10.4, 4.0, 0.5, 1.0, c.warn);
    s.line(8.0, 5.6, 8.0, 10.6, 1.4, c.cyber);
    s.fill_tri([5.4, 9.2], [10.6, 9.2], [8.0, 12.4], c.cyber);
}

fn draw_delete_lines(s: &mut IconSlot<'_>, c: &IconColors) {
    // Chamfered cyber trash/remove icon in danger accent (W18-UI-13).
    s.stroke_rect(5.6, 2.0, 10.4, 3.6, 0.4, 1.0, c.err);
    s.line(2.8, 4.2, 13.2, 4.2, 1.4, c.err);
    s.fill_rect(3.8, 4.8, 12.2, 13.8, 0.9, c.err_fill);
    s.stroke_rect(3.8, 4.8, 12.2, 13.8, 0.9, 1.15, c.err);
    s.line(6.4, 6.8, 6.4, 11.8, 1.2, c.fg);
    s.line(9.6, 6.8, 9.6, 11.8, 1.2, c.fg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use theme::{BaseTheme, ThemeSpec};

    fn extract_slot_pixels(img: &ColorImage, slot: usize, slot_px: usize) -> Vec<egui::Color32> {
        let atlas_w = img.resolution()[0];
        let mut out = Vec::with_capacity(slot_px * slot_px);
        let x0 = slot * slot_px;
        for y in 0..slot_px {
            let row = y * atlas_w + x0;
            out.extend_from_slice(&img.pixels()[row..row + slot_px]);
        }
        out
    }

    #[test]
    fn all_40_menu_icons_are_non_empty_and_distinct_across_dpi_and_themes() {
        let themes = [
            ThemeSpec::Light,
            ThemeSpec::Dark,
            ThemeSpec::AquaSplash,
            ThemeSpec::EyeComfort {
                base: BaseTheme::Light,
                strength: 50,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::Dark,
                strength: 60,
            },
            ThemeSpec::EyeComfort {
                base: BaseTheme::AquaSplash,
                strength: 60,
            },
        ];
        for spec in themes {
            let pal = theme::palette(spec);
            for slot_px in [16usize, 24, 32] {
                let atlas = build_menu_icon_atlas(slot_px, &pal);
                assert_eq!(atlas.resolution(), [slot_px * MENU_ICON_COUNT, slot_px]);
                let mut seen: HashSet<Vec<egui::Color32>> = HashSet::with_capacity(MENU_ICON_COUNT);
                for icon in MenuIcon::ALL {
                    let pixels = extract_slot_pixels(&atlas, icon.slot_index(), slot_px);
                    let non_transparent = pixels.iter().filter(|p| p.a() > 0).count();
                    assert!(
                        non_transparent >= (slot_px * slot_px) / 18,
                        "menu icon {icon:?} at {slot_px}px ({spec:?}) looks empty ({non_transparent} px)"
                    );
                    assert!(
                        seen.insert(pixels),
                        "menu icon {icon:?} at {slot_px}px ({spec:?}) duplicated another icon"
                    );
                }
                assert_eq!(seen.len(), MENU_ICON_COUNT);
            }
        }
    }

    #[test]
    fn padded_menu_atlas_fits_gpu_2048_limit_and_has_disjoint_uvs() {
        let pal = theme::palette(ThemeSpec::Dark);
        let img = build_menu_icon_atlas_padded(36, 2, &pal);
        assert!(img.resolution()[0] <= 2048 && img.resolution()[1] <= 2048);
        assert_eq!(
            img.resolution(),
            [MENU_ATLAS_COLS * 40, MENU_ATLAS_ROWS * 40]
        );
        let uv0 = MenuIcon::NewSubtitles.uv_inset(40);
        let uv1 = MenuIcon::DeleteLines.uv_inset(40);
        assert!(uv0.max.x < uv1.min.x || uv0.max.y < uv1.min.y);
        assert!(uv1.max.x <= 1.0 && uv1.max.y <= 1.0);
        assert_eq!(MenuIcon::About.slot_index(), 170);
        assert_eq!(MenuIcon::SaveSnapshot.slot_index(), 171);
        assert_eq!(MenuIcon::DeleteLines.slot_index(), 181);
    }
}
