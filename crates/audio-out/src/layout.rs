//! Channel layouts, ITU/`FFmpeg` layout-aware downmix matrices, WASAPI `WAVEFORMATEXTENSIBLE`
//! pass-through channel mapping, and Windows spatial audio bed selection.
//!
//! All math in this module is pure Rust with zero heap allocation on the audio thread.

use std::f32::consts::FRAC_1_SQRT_2;

/// Maximum channel count supported by the stack-allocated matrix mixer (covers up to 22.2).
pub const MAX_MIX_CHANNELS: usize = 24;

/// `AV_CH_FRONT_LEFT` / `SPEAKER_FRONT_LEFT`.
pub const CH_FRONT_LEFT: u64 = 0x0000_0001;
/// `AV_CH_FRONT_RIGHT` / `SPEAKER_FRONT_RIGHT`.
pub const CH_FRONT_RIGHT: u64 = 0x0000_0002;
/// `AV_CH_FRONT_CENTER` / `SPEAKER_FRONT_CENTER`.
pub const CH_FRONT_CENTER: u64 = 0x0000_0004;
/// `AV_CH_LOW_FREQUENCY` / `SPEAKER_LOW_FREQUENCY`.
pub const CH_LOW_FREQUENCY: u64 = 0x0000_0008;
/// `AV_CH_BACK_LEFT` / `SPEAKER_BACK_LEFT`.
pub const CH_BACK_LEFT: u64 = 0x0000_0010;
/// `AV_CH_BACK_RIGHT` / `SPEAKER_BACK_RIGHT`.
pub const CH_BACK_RIGHT: u64 = 0x0000_0020;
/// `AV_CH_FRONT_LEFT_OF_CENTER` / `SPEAKER_FRONT_LEFT_OF_CENTER`.
pub const CH_FRONT_LEFT_OF_CENTER: u64 = 1 << 6;
/// `AV_CH_FRONT_RIGHT_OF_CENTER` / `SPEAKER_FRONT_RIGHT_OF_CENTER`.
pub const CH_FRONT_RIGHT_OF_CENTER: u64 = 1 << 7;
/// `AV_CH_BACK_CENTER` / `SPEAKER_BACK_CENTER`.
pub const CH_BACK_CENTER: u64 = 0x0000_0100;
/// `AV_CH_SIDE_LEFT` / `SPEAKER_SIDE_LEFT`.
pub const CH_SIDE_LEFT: u64 = 0x0000_0200;
/// `AV_CH_SIDE_RIGHT` / `SPEAKER_SIDE_RIGHT`.
pub const CH_SIDE_RIGHT: u64 = 0x0000_0400;
/// `AV_CH_TOP_CENTER` / `SPEAKER_TOP_CENTER`.
pub const CH_TOP_CENTER: u64 = 1 << 11;
/// `AV_CH_TOP_FRONT_LEFT` / `SPEAKER_TOP_FRONT_LEFT`.
pub const CH_TOP_FRONT_LEFT: u64 = 1 << 12;
/// `AV_CH_TOP_FRONT_CENTER` / `SPEAKER_TOP_FRONT_CENTER`.
pub const CH_TOP_FRONT_CENTER: u64 = 1 << 13;
/// `AV_CH_TOP_FRONT_RIGHT` / `SPEAKER_TOP_FRONT_RIGHT`.
pub const CH_TOP_FRONT_RIGHT: u64 = 1 << 14;
/// `AV_CH_TOP_BACK_LEFT` / `SPEAKER_TOP_BACK_LEFT`.
pub const CH_TOP_BACK_LEFT: u64 = 1 << 15;
/// `AV_CH_TOP_BACK_CENTER` / `SPEAKER_TOP_BACK_CENTER`.
pub const CH_TOP_BACK_CENTER: u64 = 1 << 16;
/// `AV_CH_TOP_BACK_RIGHT` / `SPEAKER_TOP_BACK_RIGHT`.
pub const CH_TOP_BACK_RIGHT: u64 = 1 << 17;
/// `AV_CH_STEREO_LEFT`.
pub const CH_STEREO_LEFT: u64 = 1 << 29;
/// `AV_CH_STEREO_RIGHT`.
pub const CH_STEREO_RIGHT: u64 = 1 << 30;
/// `AV_CH_WIDE_LEFT`.
pub const CH_WIDE_LEFT: u64 = 1 << 31;
/// `AV_CH_WIDE_RIGHT`.
pub const CH_WIDE_RIGHT: u64 = 1 << 32;
/// `AV_CH_SURROUND_DIRECT_LEFT`.
pub const CH_SURROUND_DIRECT_LEFT: u64 = 1 << 33;
/// `AV_CH_SURROUND_DIRECT_RIGHT`.
pub const CH_SURROUND_DIRECT_RIGHT: u64 = 1 << 34;
/// `AV_CH_LOW_FREQUENCY_2`.
pub const CH_LOW_FREQUENCY_2: u64 = 1 << 35;
/// `AV_CH_TOP_SIDE_LEFT`.
pub const CH_TOP_SIDE_LEFT: u64 = 1 << 36;
/// `AV_CH_TOP_SIDE_RIGHT`.
pub const CH_TOP_SIDE_RIGHT: u64 = 1 << 37;
/// `AV_CH_BOTTOM_FRONT_CENTER`.
pub const CH_BOTTOM_FRONT_CENTER: u64 = 1 << 38;
/// `AV_CH_BOTTOM_FRONT_LEFT`.
pub const CH_BOTTOM_FRONT_LEFT: u64 = 1 << 39;
/// `AV_CH_BOTTOM_FRONT_RIGHT`.
pub const CH_BOTTOM_FRONT_RIGHT: u64 = 1 << 40;

const MASK_ALL_SURROUND_BITS: u64 = CH_BACK_LEFT
    | CH_BACK_RIGHT
    | CH_BACK_CENTER
    | CH_SIDE_LEFT
    | CH_SIDE_RIGHT
    | CH_FRONT_LEFT_OF_CENTER
    | CH_FRONT_RIGHT_OF_CENTER
    | CH_TOP_CENTER
    | CH_TOP_FRONT_LEFT
    | CH_TOP_FRONT_CENTER
    | CH_TOP_FRONT_RIGHT
    | CH_TOP_BACK_LEFT
    | CH_TOP_BACK_CENTER
    | CH_TOP_BACK_RIGHT
    | CH_WIDE_LEFT
    | CH_WIDE_RIGHT
    | CH_SURROUND_DIRECT_LEFT
    | CH_SURROUND_DIRECT_RIGHT
    | CH_TOP_SIDE_LEFT
    | CH_TOP_SIDE_RIGHT;

const MASK_TOP_HEIGHT_BITS: u64 = CH_TOP_CENTER
    | CH_TOP_FRONT_LEFT
    | CH_TOP_FRONT_CENTER
    | CH_TOP_FRONT_RIGHT
    | CH_TOP_BACK_LEFT
    | CH_TOP_BACK_CENTER
    | CH_TOP_BACK_RIGHT
    | CH_TOP_SIDE_LEFT
    | CH_TOP_SIDE_RIGHT;

/// `FFmpeg` `AV_CH_LAYOUT_MONO` (`FC`).
pub const MASK_MONO: u64 = CH_FRONT_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_STEREO` (`FL | FR`).
pub const MASK_STEREO: u64 = CH_FRONT_LEFT | CH_FRONT_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_2POINT1` (`FL | FR | LFE`).
pub const MASK_2POINT1: u64 = MASK_STEREO | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_SURROUND` (`FL | FR | FC`, 3.0).
pub const MASK_3POINT0: u64 = MASK_STEREO | CH_FRONT_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_3POINT1` (`FL | FR | FC | LFE`).
pub const MASK_3POINT1: u64 = MASK_3POINT0 | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_4POINT0` (`FL | FR | FC | BC`).
pub const MASK_4POINT0: u64 = MASK_3POINT0 | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_4POINT1` (`FL | FR | FC | LFE | BC`).
pub const MASK_4POINT1: u64 = MASK_4POINT0 | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_QUAD` (`FL | FR | BL | BR`).
pub const MASK_QUAD: u64 = MASK_STEREO | CH_BACK_LEFT | CH_BACK_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_2_2` (`FL | FR | SL | SR`).
pub const MASK_QUAD_SIDE: u64 = MASK_STEREO | CH_SIDE_LEFT | CH_SIDE_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_5POINT0_BACK` (`FL | FR | FC | BL | BR`).
pub const MASK_5POINT0_BACK: u64 = MASK_3POINT0 | CH_BACK_LEFT | CH_BACK_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_5POINT0` (`FL | FR | FC | SL | SR`).
pub const MASK_5POINT0_SIDE: u64 = MASK_3POINT0 | CH_SIDE_LEFT | CH_SIDE_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_5POINT1_BACK` (`FL | FR | FC | LFE | BL | BR`).
pub const MASK_5POINT1_BACK: u64 = MASK_5POINT0_BACK | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_5POINT1` (`FL | FR | FC | LFE | SL | SR`, `5.1(side)`).
pub const MASK_5POINT1_SIDE: u64 = MASK_5POINT0_SIDE | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_6POINT0` (`FL | FR | FC | BC | SL | SR`).
pub const MASK_6POINT0: u64 = MASK_5POINT0_SIDE | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_6POINT1` (`FL | FR | FC | LFE | BC | SL | SR`).
pub const MASK_6POINT1: u64 = MASK_5POINT1_SIDE | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_6POINT1_BACK` (`FL | FR | FC | LFE | BL | BR | BC`).
pub const MASK_6POINT1_BACK: u64 = MASK_5POINT1_BACK | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT0` (`FL | FR | FC | BL | BR | SL | SR`).
pub const MASK_7POINT0: u64 = MASK_5POINT0_BACK | CH_SIDE_LEFT | CH_SIDE_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT1` (`FL | FR | FC | LFE | BL | BR | SL | SR`).
pub const MASK_7POINT1: u64 = MASK_5POINT1_BACK | CH_SIDE_LEFT | CH_SIDE_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT1_WIDE` (`FL | FR | FC | LFE | BL | BR | FLC | FRC`).
pub const MASK_7POINT1_WIDE: u64 =
    MASK_5POINT1_BACK | CH_FRONT_LEFT_OF_CENTER | CH_FRONT_RIGHT_OF_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_5POINT1POINT2` (`FL | FR | FC | LFE | SL | SR | TFL | TFR`).
pub const MASK_5POINT1POINT2: u64 = MASK_5POINT1_SIDE | CH_TOP_FRONT_LEFT | CH_TOP_FRONT_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT1POINT2` (`7.1 | TSL | TSR`).
pub const MASK_7POINT1POINT2: u64 = MASK_7POINT1 | CH_TOP_SIDE_LEFT | CH_TOP_SIDE_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT1POINT4_BACK` (`7.1 | TFL | TFR | TBL | TBR`).
pub const MASK_7POINT1POINT4: u64 =
    MASK_7POINT1 | CH_TOP_FRONT_LEFT | CH_TOP_FRONT_RIGHT | CH_TOP_BACK_LEFT | CH_TOP_BACK_RIGHT;

// Windows `ISpatialAudioClient` `AudioObjectType` static bed constants (from `SpatialAudioClient.h`).
/// `AudioObjectType_FrontLeft`.
pub const SPATIAL_OBJ_FRONT_LEFT: u32 = 1 << 1;
/// `AudioObjectType_FrontRight`.
pub const SPATIAL_OBJ_FRONT_RIGHT: u32 = 1 << 2;
/// `AudioObjectType_FrontCenter`.
pub const SPATIAL_OBJ_FRONT_CENTER: u32 = 1 << 3;
/// `AudioObjectType_LowFrequency`.
pub const SPATIAL_OBJ_LOW_FREQUENCY: u32 = 1 << 4;
/// `AudioObjectType_SideLeft`.
pub const SPATIAL_OBJ_SIDE_LEFT: u32 = 1 << 5;
/// `AudioObjectType_SideRight`.
pub const SPATIAL_OBJ_SIDE_RIGHT: u32 = 1 << 6;
/// `AudioObjectType_BackLeft`.
pub const SPATIAL_OBJ_BACK_LEFT: u32 = 1 << 7;
/// `AudioObjectType_BackRight`.
pub const SPATIAL_OBJ_BACK_RIGHT: u32 = 1 << 8;
/// `AudioObjectType_TopFrontLeft`.
pub const SPATIAL_OBJ_TOP_FRONT_LEFT: u32 = 1 << 9;
/// `AudioObjectType_TopFrontRight`.
pub const SPATIAL_OBJ_TOP_FRONT_RIGHT: u32 = 1 << 10;
/// `AudioObjectType_TopBackLeft`.
pub const SPATIAL_OBJ_TOP_BACK_LEFT: u32 = 1 << 11;
/// `AudioObjectType_TopBackRight`.
pub const SPATIAL_OBJ_TOP_BACK_RIGHT: u32 = 1 << 12;
/// `AudioObjectType_BackCenter` (`SpatialAudioClient.h`).
pub const SPATIAL_OBJ_BACK_CENTER: u32 = 1 << 17;

/// Bitmask of all surround / height static spatial audio object types.
pub const SPATIAL_SURROUND_OBJ_MASK: u32 = SPATIAL_OBJ_SIDE_LEFT
    | SPATIAL_OBJ_SIDE_RIGHT
    | SPATIAL_OBJ_BACK_LEFT
    | SPATIAL_OBJ_BACK_RIGHT
    | SPATIAL_OBJ_BACK_CENTER
    | SPATIAL_OBJ_TOP_FRONT_LEFT
    | SPATIAL_OBJ_TOP_FRONT_RIGHT
    | SPATIAL_OBJ_TOP_BACK_LEFT
    | SPATIAL_OBJ_TOP_BACK_RIGHT;

/// Static channel order for `5.0` spatial bed.
pub const SPATIAL_BED_5POINT0: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_BACK_LEFT,
    SPATIAL_OBJ_BACK_RIGHT,
];

/// Static channel order for `5.1` (back surrounds) spatial bed.
pub const SPATIAL_BED_5POINT1_BACK: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_LEFT,
    SPATIAL_OBJ_BACK_RIGHT,
];

/// Static channel order for `5.1(side)` spatial bed.
pub const SPATIAL_BED_5POINT1_SIDE: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_SIDE_LEFT,
    SPATIAL_OBJ_SIDE_RIGHT,
];

/// Static channel order for `6.1` (`FL, FR, FC, LFE, BC, SL, SR`) spatial bed.
pub const SPATIAL_BED_6POINT1: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_CENTER,
    SPATIAL_OBJ_SIDE_LEFT,
    SPATIAL_OBJ_SIDE_RIGHT,
];

/// Static channel order for `6.1(back)` (`FL, FR, FC, LFE, BL, BR, BC`) spatial bed.
pub const SPATIAL_BED_6POINT1_BACK: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_LEFT,
    SPATIAL_OBJ_BACK_RIGHT,
    SPATIAL_OBJ_BACK_CENTER,
];

/// Static channel order for `7.1` spatial bed.
pub const SPATIAL_BED_7POINT1: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_LEFT,
    SPATIAL_OBJ_BACK_RIGHT,
    SPATIAL_OBJ_SIDE_LEFT,
    SPATIAL_OBJ_SIDE_RIGHT,
];

/// Static channel order for `7.1.4` spatial bed (`7.1 | TFL | TFR | TBL | TBR`).
pub const SPATIAL_BED_7POINT1POINT4: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_LEFT,
    SPATIAL_OBJ_BACK_RIGHT,
    SPATIAL_OBJ_SIDE_LEFT,
    SPATIAL_OBJ_SIDE_RIGHT,
    SPATIAL_OBJ_TOP_FRONT_LEFT,
    SPATIAL_OBJ_TOP_FRONT_RIGHT,
    SPATIAL_OBJ_TOP_BACK_LEFT,
    SPATIAL_OBJ_TOP_BACK_RIGHT,
];

/// Standard speaker channel layouts supported for downmix, pass-through, and spatial rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChannelLayout {
    /// 1 channel: `FC`.
    Mono,
    /// 2 channels: `FL, FR`.
    Stereo,
    /// 3 channels: `FL, FR, LFE`.
    Layout2Point1,
    /// 3 channels: `FL, FR, FC`.
    Layout3Point0,
    /// 4 channels: `FL, FR, BL, BR` (or `FL, FR, SL, SR`).
    Quad,
    /// 5 channels: `FL, FR, FC, BL, BR` (or `FL, FR, FC, SL, SR`).
    Layout5Point0,
    /// 6 channels: `FL, FR, FC, LFE, BL, BR` (`5.1` back surrounds).
    Layout5Point1,
    /// 6 channels: `FL, FR, FC, LFE, SL, SR` (`5.1(side)` side surrounds, e.g. E-AC3 / AAC).
    Layout5Point1Side,
    /// 7 channels: `FL, FR, FC, LFE, BC, SL, SR` (`6.1`).
    Layout6Point1,
    /// 7 channels: `FL, FR, FC, LFE, BL, BR, BC` (`6.1(back)`).
    Layout6Point1Back,
    /// 8 channels: `FL, FR, FC, LFE, BL, BR, SL, SR` (`7.1`).
    Layout7Point1,
    /// Arbitrary `FFmpeg`/`WASAPI` speaker bitmask layout (`4.0`, `3.1`, `4.1`, `6.0`, `7.0`,
    /// `7.1(wide)`, `5.1.2`, `7.1.2`, `7.1.4`, `22.2`, etc.) ordered by ascending bit index.
    Mask { mask: u64, channels: u16 },
    /// Fallback for unlabelled non-standard channel counts.
    Custom(u16),
}

impl ChannelLayout {
    /// Infers a layout from an `FFmpeg` `AVChannelLayout.u.mask` and channel count.
    ///
    /// Exact speaker bitmasks outside the classic enum variants (such as `4.0 = FL|FR|FC|BC`,
    /// `3.1`, `4.1`, `6.0`, `7.0`, `7.1(wide)`, `5.1.2`, `7.1.2`, `7.1.4`, and `22.2`) are
    /// preserved via [`Self::Mask`] instead of colliding on channel count. Falls back to
    /// [`Self::from_channel_count`] only when `mask == 0` or mismatched.
    #[must_use]
    pub const fn from_ffmpeg_mask(mask: u64, channels: u16) -> Self {
        match (mask, channels) {
            (MASK_MONO, 1) => Self::Mono,
            (MASK_STEREO, 2) => Self::Stereo,
            (MASK_2POINT1, 3) => Self::Layout2Point1,
            (MASK_3POINT0, 3) => Self::Layout3Point0,
            (MASK_QUAD | MASK_QUAD_SIDE, 4) => Self::Quad,
            (MASK_5POINT0_BACK | MASK_5POINT0_SIDE, 5) => Self::Layout5Point0,
            (MASK_5POINT1_BACK, 6) => Self::Layout5Point1,
            (MASK_5POINT1_SIDE, 6) => Self::Layout5Point1Side,
            (MASK_6POINT1, 7) => Self::Layout6Point1,
            (MASK_6POINT1_BACK, 7) => Self::Layout6Point1Back,
            (MASK_7POINT1, 8) => Self::Layout7Point1,
            _ if mask != 0 && channels > 0 && mask.count_ones() == channels as u32 => {
                Self::Mask { mask, channels }
            }
            _ => Self::from_channel_count(channels),
        }
    }

    /// Infers a standard layout from a Windows WASAPI `WAVEFORMATEXTENSIBLE::dwChannelMask`.
    #[must_use]
    pub const fn from_wasapi_mask(mask: u32, channels: u16) -> Self {
        Self::from_ffmpeg_mask(mask as u64, channels)
    }

    /// Infers the default standard layout from channel count alone.
    #[must_use]
    pub const fn from_channel_count(channels: u16) -> Self {
        match channels {
            1 => Self::Mono,
            2 => Self::Stereo,
            3 => Self::Layout2Point1,
            4 => Self::Quad,
            5 => Self::Layout5Point0,
            6 => Self::Layout5Point1Side,
            7 => Self::Layout6Point1,
            8 => Self::Layout7Point1,
            other => Self::Custom(if other == 0 { 1 } else { other }),
        }
    }

    /// Number of interleaved channels in this layout.
    #[must_use]
    pub const fn channels(self) -> u16 {
        match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::Layout2Point1 | Self::Layout3Point0 => 3,
            Self::Quad => 4,
            Self::Layout5Point0 => 5,
            Self::Layout5Point1 | Self::Layout5Point1Side => 6,
            Self::Layout6Point1 | Self::Layout6Point1Back => 7,
            Self::Layout7Point1 => 8,
            Self::Mask { channels, .. } | Self::Custom(channels) => {
                if channels == 0 {
                    1
                } else {
                    channels
                }
            }
        }
    }

    /// Corresponding `FFmpeg` `AVChannelLayout.u.mask` bitmask (`0` for unlabelled `Custom`).
    #[must_use]
    pub const fn ffmpeg_mask(self) -> u64 {
        match self {
            Self::Mono => MASK_MONO,
            Self::Stereo => MASK_STEREO,
            Self::Layout2Point1 => MASK_2POINT1,
            Self::Layout3Point0 => MASK_3POINT0,
            Self::Quad => MASK_QUAD,
            Self::Layout5Point0 => MASK_5POINT0_BACK,
            Self::Layout5Point1 => MASK_5POINT1_BACK,
            Self::Layout5Point1Side => MASK_5POINT1_SIDE,
            Self::Layout6Point1 => MASK_6POINT1,
            Self::Layout6Point1Back => MASK_6POINT1_BACK,
            Self::Layout7Point1 => MASK_7POINT1,
            Self::Mask { mask, .. } => mask,
            Self::Custom(_) => 0,
        }
    }

    /// Corresponding Windows `WAVEFORMATEXTENSIBLE::dwChannelMask` (`SPEAKER_*` bitmask).
    #[must_use]
    pub const fn wasapi_channel_mask(self) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        {
            (self.ffmpeg_mask() & 0x0003_FFFF) as u32
        }
    }

    /// `true` for surround / height layouts (`>= 4` ch with surround/height speakers, or `5.0..=7.1.4`)
    /// that benefit from Windows spatial audio or multichannel pass-through.
    #[must_use]
    pub const fn is_surround(self) -> bool {
        match self {
            Self::Layout5Point0
            | Self::Layout5Point1
            | Self::Layout5Point1Side
            | Self::Layout6Point1
            | Self::Layout6Point1Back
            | Self::Layout7Point1 => true,
            Self::Mask { mask, channels } => channels >= 4 && (mask & MASK_ALL_SURROUND_BITS) != 0,
            Self::Mono
            | Self::Stereo
            | Self::Layout2Point1
            | Self::Layout3Point0
            | Self::Quad
            | Self::Custom(_) => false,
        }
    }
}

/// Resolves the WASAPI endpoint [`ChannelLayout`] from the negotiated channel count and optional
/// `WAVEFORMATEXTENSIBLE::dwChannelMask`.
///
/// Always maps 1-channel endpoints to [`ChannelLayout::Mono`] and 2-channel endpoints to
/// [`ChannelLayout::Stereo`] regardless of driver-specific channel mask quirks, and uses the
/// WASAPI mask when non-zero for multichannel (`>= 3`) endpoints.
#[must_use]
pub const fn negotiate_endpoint_layout(
    device_channels: u16,
    device_channel_mask: Option<u32>,
) -> ChannelLayout {
    if device_channels <= 1 {
        return ChannelLayout::Mono;
    }
    if device_channels == 2 {
        return ChannelLayout::Stereo;
    }
    match device_channel_mask {
        Some(mask) if mask != 0 => ChannelLayout::from_wasapi_mask(mask, device_channels),
        _ => ChannelLayout::from_channel_count(device_channels),
    }
}

/// Transparent soft-knee peak limiter for downmix rows whose coefficient L1 sum exceeds `1.0`.
#[inline]
#[must_use]
pub fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.95;
    const HEADROOM: f32 = 1.0 - KNEE;
    let ax = x.abs();
    if ax <= KNEE {
        return x;
    }
    let excess = ax - KNEE;
    let limited = KNEE + HEADROOM * (excess / (HEADROOM + excess));
    limited.copysign(x)
}

/// Decision made by spatial audio selection logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpatialAudioDecision {
    /// Use `ISpatialAudioClient` with the chosen bed layout and static `AudioObjectType` list.
    UseSpatial {
        bed_layout: ChannelLayout,
        object_types: &'static [u32],
        object_mask: u32,
    },
    /// Fall back to standard WASAPI (multichannel pass-through or layout-aware downmix).
    FallbackStandardWasapi,
}

/// Bitwise OR of all `AudioObjectType` flags in `types`.
#[must_use]
pub const fn spatial_object_mask(types: &[u32]) -> u32 {
    let mut mask = 0u32;
    let mut i = 0;
    while i < types.len() {
        mask |= types[i];
        i += 1;
    }
    mask
}

/// Selects the static spatial bed for `src_layout` given the user's `spatial_enabled` preference,
/// the endpoint's `native_object_mask` from `ISpatialAudioClient::GetNativeStaticObjectTypeMask`,
/// and `max_dynamic_objects` from `ISpatialAudioClient::GetMaxDynamicObjectCount`.
///
/// Per Microsoft's Windows Spatial Sound specification, `GetMaxDynamicObjectCount` returns `0`
/// whenever Windows Spatial Sound (Windows Sonic / Dolby Atmos) is OFF or unavailable on the
/// endpoint, even if `IsSpatialAudioStreamAvailable` returns `S_OK`. Checking
/// `max_dynamic_objects == 0` guarantees we always fall back to standard WASAPI downmix when
/// Windows Spatial Sound is disabled.
#[must_use]
pub const fn select_spatial_bed_with_dynamic_count(
    src_layout: ChannelLayout,
    spatial_enabled: bool,
    native_object_mask: u32,
    max_dynamic_objects: u32,
) -> SpatialAudioDecision {
    if max_dynamic_objects == 0 {
        return SpatialAudioDecision::FallbackStandardWasapi;
    }
    select_spatial_bed(src_layout, spatial_enabled, native_object_mask)
}

/// Returns the ordered spatial audio static bed candidates for `src_layout` from richest
/// matching bed down to fallback surround beds.
#[must_use]
pub const fn spatial_bed_candidates(
    src_layout: ChannelLayout,
) -> &'static [(ChannelLayout, &'static [u32])] {
    const BED_714: ChannelLayout = ChannelLayout::Mask {
        mask: MASK_7POINT1POINT4,
        channels: 12,
    };
    match src_layout {
        ChannelLayout::Layout5Point0 => &[
            (ChannelLayout::Layout5Point0, SPATIAL_BED_5POINT0),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
        ],
        ChannelLayout::Layout5Point1 => &[
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
        ],
        ChannelLayout::Layout5Point1Side => &[
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
        ],
        ChannelLayout::Layout6Point1 => &[
            (ChannelLayout::Layout6Point1, SPATIAL_BED_6POINT1),
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
            (ChannelLayout::Layout6Point1Back, SPATIAL_BED_6POINT1_BACK),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
        ],
        ChannelLayout::Layout6Point1Back => &[
            (ChannelLayout::Layout6Point1Back, SPATIAL_BED_6POINT1_BACK),
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
            (ChannelLayout::Layout6Point1, SPATIAL_BED_6POINT1),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
        ],
        ChannelLayout::Layout7Point1 => &[
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
        ],
        ChannelLayout::Mask { mask, channels }
            if channels >= 4 && (mask & MASK_ALL_SURROUND_BITS) != 0 =>
        {
            if (mask & MASK_TOP_HEIGHT_BITS) != 0 {
                &[
                    (BED_714, SPATIAL_BED_7POINT1POINT4),
                    (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
                    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
                    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
                ]
            } else if channels >= 7 {
                &[
                    (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
                    (ChannelLayout::Layout6Point1, SPATIAL_BED_6POINT1),
                    (ChannelLayout::Layout6Point1Back, SPATIAL_BED_6POINT1_BACK),
                    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
                    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
                ]
            } else if (mask & CH_BACK_CENTER) != 0 {
                &[
                    (ChannelLayout::Layout6Point1, SPATIAL_BED_6POINT1),
                    (ChannelLayout::Layout6Point1Back, SPATIAL_BED_6POINT1_BACK),
                    (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
                    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
                    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
                    (ChannelLayout::Layout5Point0, SPATIAL_BED_5POINT0),
                ]
            } else if (mask & CH_LOW_FREQUENCY) != 0 {
                &[
                    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
                    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
                    (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
                ]
            } else {
                &[
                    (ChannelLayout::Layout5Point0, SPATIAL_BED_5POINT0),
                    (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
                    (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
                    (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
                ]
            }
        }
        _ => &[],
    }
}

/// Calibrated per-object gain applied to discrete `ISpatialAudioClient` static bed objects so
/// Windows Sonic / Dolby Atmos / DTS:X / Off loudness matches Aegisub without clipping while
/// keeping mono and stereo at strict unity (`1.0`).
///
/// - Base scale is [`stereo_downmix_norm(bed_layout, levels)`], honouring stream
///   `AV_FRAME_DATA_DOWNMIX_INFO` identically across Spatial and standard downmix outputs.
/// - When `max_dynamic_objects >= 128` (e.g. Windows Sonic's 128-object spatializer, which sums the
///   center object without a `-3 dB` ITU-R BS.775 stereo pan attenuation) and `bed_layout` has
///   `non_lfe > 2`, applies an extra `FRAC_1_SQRT_2` (`-3.01 dB`) trim.
#[must_use]
pub fn spatial_bed_gain_for_client(
    bed_layout: ChannelLayout,
    levels: DownmixLevels,
    max_dynamic_objects: u32,
) -> f32 {
    let mask = bed_layout.ffmpeg_mask();
    let total = if mask != 0 {
        mask.count_ones()
    } else {
        u32::from(bed_layout.channels())
    };
    let lfe = (mask & (CH_LOW_FREQUENCY | CH_LOW_FREQUENCY_2)).count_ones();
    let non_lfe = total.saturating_sub(lfe);
    if non_lfe <= 2 {
        return 1.0;
    }
    let base = stereo_downmix_norm(bed_layout, levels);
    if max_dynamic_objects >= 128 {
        base * FRAC_1_SQRT_2
    } else {
        base
    }
}

/// Default calibrated spatial bed gain (`max_dynamic_objects = 0`, default [`DownmixLevels`]).
#[must_use]
pub fn spatial_bed_gain(bed_layout: ChannelLayout) -> f32 {
    spatial_bed_gain_for_client(bed_layout, DownmixLevels::default(), 0)
}

/// Selects the static spatial bed for `src_layout` given the user's `spatial_enabled` preference
/// and the endpoint's `native_object_mask` from `ISpatialAudioClient::GetNativeStaticObjectTypeMask`.
///
/// Falls back to [`SpatialAudioDecision::FallbackStandardWasapi`] when spatial audio is disabled,
/// the source is not surround (e.g. mono/stereo), or the endpoint does not expose a compatible
/// static bed.
#[must_use]
pub const fn select_spatial_bed(
    src_layout: ChannelLayout,
    spatial_enabled: bool,
    native_object_mask: u32,
) -> SpatialAudioDecision {
    if !spatial_enabled || !src_layout.is_surround() || native_object_mask == 0 {
        return SpatialAudioDecision::FallbackStandardWasapi;
    }

    let preferred = spatial_bed_candidates(src_layout);
    let mut i = 0;
    while i < preferred.len() {
        let (bed_layout, object_types) = preferred[i];
        let mask = spatial_object_mask(object_types);
        if (native_object_mask & mask) == mask {
            return SpatialAudioDecision::UseSpatial {
                bed_layout,
                object_types,
                object_mask: mask,
            };
        }
        i += 1;
    }

    SpatialAudioDecision::FallbackStandardWasapi
}

/// Precomputed channel-mapping / downmix matrix between `src_layout` and `dst_layout`.
///
/// Guarantees:
/// - Equal-channel matching layouts set [`Self::is_identity`] so callers can take the zero-cost
///   direct copy path with no matrix multiplication.
/// - Downmix matrices follow ITU-R BS.775 / `FFmpeg` (`center = -3 dB`, `surround = -3 dB`,
///   `lfe = 0.0`, normalized by power-preserving RMS `1 / sqrt(max_row_energy)` + [`soft_limit`])
///   so loudness and L/R balance match Aegisub with zero clipping.
/// - Pass-through mappings place each source speaker onto its exact WASAPI `WAVEFORMATEXTENSIBLE`
///   slot (including distinguishing `5.1` back surrounds vs `5.1(side)` side surrounds on 7.1).
#[derive(Debug, Clone)]
pub struct ChannelMixer {
    src_ch: usize,
    dst_ch: usize,
    /// Row-major coefficients: `matrix[dst][src]`.
    matrix: [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
    /// `true` when `src_ch == dst_ch` and output channel `i` is `1.0 * input[i]`.
    is_identity: bool,
    /// `true` when at least one output row has L1 norm `> 1.0`, enabling [`soft_limit`].
    needs_limiter: bool,
}

/// ITU-R BS.775 / `FFmpeg` `libswresample` downmix coefficients (linear amplitude ratios).
///
/// Defaults match `libswresample`'s standard `-3 dB` center/surround and `0.0` LFE levels when
/// stream metadata does not supply custom coefficients.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownmixLevels {
    /// Front-center linear mix gain (default `FRAC_1_SQRT_2`, `-3 dB`).
    pub center_mix_level: f32,
    /// Surround (`SL/SR`/`BL/BR`) linear mix gain (default `FRAC_1_SQRT_2`, `-3 dB`).
    pub surround_mix_level: f32,
    /// Low-frequency effects (`LFE`) linear mix gain (default `0.0`).
    pub lfe_mix_level: f32,
}

impl Default for DownmixLevels {
    fn default() -> Self {
        Self {
            center_mix_level: FRAC_1_SQRT_2,
            surround_mix_level: FRAC_1_SQRT_2,
            lfe_mix_level: 0.0,
        }
    }
}

impl DownmixLevels {
    /// Clamps any non-finite or negative metadata values safely while preserving valid gains.
    #[must_use]
    pub const fn sanitized(self) -> Self {
        let c = if self.center_mix_level.is_finite() && self.center_mix_level >= 0.0 {
            if self.center_mix_level > 4.0 {
                4.0
            } else {
                self.center_mix_level
            }
        } else {
            FRAC_1_SQRT_2
        };
        let s = if self.surround_mix_level.is_finite() && self.surround_mix_level >= 0.0 {
            if self.surround_mix_level > 4.0 {
                4.0
            } else {
                self.surround_mix_level
            }
        } else {
            FRAC_1_SQRT_2
        };
        let lfe = if self.lfe_mix_level.is_finite() && self.lfe_mix_level >= 0.0 {
            if self.lfe_mix_level > 4.0 {
                4.0
            } else {
                self.lfe_mix_level
            }
        } else {
            0.0
        };
        Self {
            center_mix_level: c,
            surround_mix_level: s,
            lfe_mix_level: lfe,
        }
    }
}

impl ChannelMixer {
    /// Builds the channel mapping / downmix matrix using default `FFmpeg` `-3 dB` mix levels.
    #[must_use]
    pub fn new(src_layout: ChannelLayout, dst_layout: ChannelLayout) -> Self {
        Self::new_with_downmix(src_layout, dst_layout, DownmixLevels::default())
    }

    /// Builds the channel mapping / downmix matrix from `src_layout` to `dst_layout` using
    /// explicit `levels` (such as `AV_FRAME_DATA_DOWNMIX_INFO` stream metadata).
    #[must_use]
    pub fn new_with_downmix(
        src_layout: ChannelLayout,
        dst_layout: ChannelLayout,
        levels: DownmixLevels,
    ) -> Self {
        let levels = levels.sanitized();
        let src_ch = usize::from(src_layout.channels());
        let dst_ch = usize::from(dst_layout.channels());

        if src_ch > MAX_MIX_CHANNELS || dst_ch > MAX_MIX_CHANNELS {
            return Self {
                src_ch,
                dst_ch,
                matrix: [[0.0; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
                is_identity: src_ch == dst_ch,
                needs_limiter: false,
            };
        }

        let mut matrix = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];

        match dst_layout {
            ChannelLayout::Mono => build_to_mono(src_layout, levels, &mut matrix[0]),
            ChannelLayout::Stereo => build_to_stereo(src_layout, levels, &mut matrix),
            _ => build_to_multichannel(src_layout, dst_layout, &mut matrix),
        }

        let mut needs_limiter = false;
        for row in matrix.iter().take(dst_ch) {
            let sum: f32 = row.iter().take(src_ch).map(|c| c.abs()).sum();
            if sum > 1.0 + 1e-6 {
                needs_limiter = true;
                break;
            }
        }

        let is_identity = src_ch == dst_ch && check_identity(&matrix, src_ch);

        Self {
            src_ch,
            dst_ch,
            matrix,
            is_identity,
            needs_limiter,
        }
    }

    /// Builds a stereo-downmix matrix that targets `dst_layout`, placing the calibrated stereo
    /// mix (`FL`, `FR`) on the destination endpoint's front left/right channels and zeroing any
    /// remaining multichannel bed channels (`2..dst_ch`, e.g., virtual 7.1 Atmos beds).
    ///
    /// - For `Mono` or `Stereo` destinations (or `<= 2` ch sources), matches
    ///   [`Self::new_with_downmix`] identically.
    /// - For `> 2` ch sources onto `> 2` ch virtualized endpoints, avoids feeding raw discrete
    ///   surround/height/LFE channels into an endpoint virtualizer so loudness and L/R balance stay
    ///   identical to stereo WASAPI and `libswresample`.
    #[must_use]
    pub fn new_stereo_downmix_to_layout(
        src_layout: ChannelLayout,
        dst_layout: ChannelLayout,
        levels: DownmixLevels,
    ) -> Self {
        let levels = levels.sanitized();
        let src_ch = usize::from(src_layout.channels());
        let dst_ch = usize::from(dst_layout.channels());
        if dst_ch <= 2 || src_ch <= 2 || src_ch > MAX_MIX_CHANNELS || dst_ch > MAX_MIX_CHANNELS {
            return Self::new_with_downmix(src_layout, dst_layout, levels);
        }

        let mut stereo = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];
        build_to_stereo(src_layout, levels, &mut stereo);

        let (dst_arr, dst_len) = layout_speaker_list(dst_layout);
        let dst_speakers = &dst_arr[..dst_len];
        let left_slot = find_speaker(dst_speakers, Speaker::Fl).unwrap_or(0);
        let right_slot = find_speaker(dst_speakers, Speaker::Fr).unwrap_or(1);

        let mut matrix = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];
        matrix[left_slot][..src_ch].copy_from_slice(&stereo[0][..src_ch]);
        matrix[right_slot][..src_ch].copy_from_slice(&stereo[1][..src_ch]);

        Self {
            src_ch,
            dst_ch,
            matrix,
            is_identity: false,
            needs_limiter: false,
        }
    }

    /// `true` when this mixer is an exact 1:1 identity copy (`src_ch == dst_ch` and `dst[i] = src[i]`).
    #[must_use]
    pub const fn is_identity(&self) -> bool {
        self.is_identity
    }

    /// `true` when at least one output row has L1 norm `> 1.0` and [`soft_limit`] is applied.
    #[must_use]
    pub const fn needs_limiter(&self) -> bool {
        self.needs_limiter
    }

    /// Number of input channels.
    #[must_use]
    pub const fn src_channels(&self) -> usize {
        self.src_ch
    }

    /// Number of output channels.
    #[must_use]
    pub const fn dst_channels(&self) -> usize {
        self.dst_ch
    }

    /// Matrix coefficient mapping `src` channel into `dst` channel (`0.0` if out of bounds).
    #[must_use]
    pub fn coeff(&self, dst: usize, src: usize) -> f32 {
        if dst < self.dst_ch
            && src < self.src_ch
            && dst < MAX_MIX_CHANNELS
            && src < MAX_MIX_CHANNELS
        {
            self.matrix[dst][src]
        } else {
            0.0
        }
    }

    /// Sum of absolute coefficients for output channel `dst`.
    #[must_use]
    pub fn row_abs_sum(&self, dst: usize) -> f32 {
        if dst < self.dst_ch && dst < MAX_MIX_CHANNELS && self.src_ch <= MAX_MIX_CHANNELS {
            self.matrix[dst]
                .iter()
                .take(self.src_ch)
                .map(|c| c.abs())
                .sum()
        } else {
            0.0
        }
    }

    /// Maps `src` interleaved frames onto `dst` with an optional per-frame linear gain ramp.
    #[inline]
    pub fn mix_frames(&self, src: &[f32], dst: &mut [f32], gain: &mut f32, step: f32) {
        let src_ch = self.src_ch;
        let dst_ch = self.dst_ch;

        if self.is_identity {
            if step == 0.0 {
                let g = *gain;
                if g.to_bits() == 1.0f32.to_bits() {
                    dst.copy_from_slice(src);
                } else {
                    for (o, &i) in dst.iter_mut().zip(src) {
                        *o = i * g;
                    }
                }
                return;
            }
            for (s, d) in src.chunks_exact(src_ch).zip(dst.chunks_exact_mut(dst_ch)) {
                let g = *gain;
                for (o, &i) in d.iter_mut().zip(s) {
                    *o = i * g;
                }
                *gain += step;
            }
            return;
        }

        if src_ch <= MAX_MIX_CHANNELS && dst_ch <= MAX_MIX_CHANNELS {
            if dst_ch == 2 {
                self.mix_to_stereo(src, dst, gain, step);
                return;
            }
            let limit = self.needs_limiter;
            for (s, d) in src.chunks_exact(src_ch).zip(dst.chunks_exact_mut(dst_ch)) {
                let g = *gain;
                for (di, out_sample) in d.iter_mut().enumerate() {
                    let row = &self.matrix[di];
                    let mut acc = 0.0f32;
                    for (si, &in_sample) in s.iter().enumerate() {
                        acc += in_sample * row[si];
                    }
                    let shaped = if limit { soft_limit(acc) } else { acc };
                    *out_sample = shaped * g;
                }
                *gain += step;
            }
            return;
        }

        // Fallback for >8 channel streams: balanced normalized downmix or zero-padded pass-through.
        for (s, d) in src.chunks_exact(src_ch).zip(dst.chunks_exact_mut(dst_ch)) {
            let g = *gain;
            if src_ch == 1 {
                d.fill(s[0] * g);
            } else if src_ch > dst_ch {
                d.fill(0.0);
                for (i, &v) in s.iter().enumerate() {
                    d[i % dst_ch] += v;
                }
                let scale = g / (src_ch.div_ceil(dst_ch) as f32);
                for o in d.iter_mut() {
                    *o *= scale;
                }
            } else {
                for (i, o) in d.iter_mut().enumerate() {
                    *o = if i < src_ch { s[i] * g } else { 0.0 };
                }
            }
            *gain += step;
        }
    }

    /// Specialized tight inner loop for downmixing/upmixing into stereo (`dst_ch == 2`).
    #[inline]
    fn mix_to_stereo(&self, src: &[f32], dst: &mut [f32], gain: &mut f32, step: f32) {
        let src_ch = self.src_ch;
        let row_l = &self.matrix[0];
        let row_r = &self.matrix[1];
        let limit = self.needs_limiter;

        if step == 0.0 {
            let g = *gain;
            if limit {
                for (s, d) in src.chunks_exact(src_ch).zip(dst.as_chunks_mut::<2>().0) {
                    let mut l = 0.0f32;
                    let mut r = 0.0f32;
                    for (si, &sample) in s.iter().enumerate() {
                        l += sample * row_l[si];
                        r += sample * row_r[si];
                    }
                    d[0] = soft_limit(l) * g;
                    d[1] = soft_limit(r) * g;
                }
            } else {
                for (s, d) in src.chunks_exact(src_ch).zip(dst.as_chunks_mut::<2>().0) {
                    let mut l = 0.0f32;
                    let mut r = 0.0f32;
                    for (si, &sample) in s.iter().enumerate() {
                        l += sample * row_l[si];
                        r += sample * row_r[si];
                    }
                    d[0] = l * g;
                    d[1] = r * g;
                }
            }
            return;
        }

        if limit {
            for (s, d) in src.chunks_exact(src_ch).zip(dst.as_chunks_mut::<2>().0) {
                let g = *gain;
                let mut l = 0.0f32;
                let mut r = 0.0f32;
                for (si, &sample) in s.iter().enumerate() {
                    l += sample * row_l[si];
                    r += sample * row_r[si];
                }
                d[0] = soft_limit(l) * g;
                d[1] = soft_limit(r) * g;
                *gain += step;
            }
        } else {
            for (s, d) in src.chunks_exact(src_ch).zip(dst.as_chunks_mut::<2>().0) {
                let g = *gain;
                let mut l = 0.0f32;
                let mut r = 0.0f32;
                for (si, &sample) in s.iter().enumerate() {
                    l += sample * row_l[si];
                    r += sample * row_r[si];
                }
                d[0] = l * g;
                d[1] = r * g;
                *gain += step;
            }
        }
    }
}

fn check_identity(matrix: &[[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS], ch: usize) -> bool {
    for (r, row) in matrix.iter().enumerate().take(ch) {
        for (c, &val) in row.iter().enumerate().take(ch) {
            let expected = if r == c { 1.0f32 } else { 0.0f32 };
            if (val - expected).abs() > 1e-6 {
                return false;
            }
        }
    }
    true
}

fn stereo_matrix_max_row_abs_sum(
    m: &[[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
    src_ch: usize,
) -> f32 {
    let sum_l: f32 = m[0].iter().take(src_ch).map(|&v| v.abs()).sum();
    let sum_r: f32 = m[1].iter().take(src_ch).map(|&v| v.abs()).sum();
    sum_l.max(sum_r)
}

fn fill_stereo_unnormalized(
    src: ChannelLayout,
    levels: DownmixLevels,
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) -> usize {
    let c = levels.center_mix_level;
    let s = levels.surround_mix_level;
    let lfe = levels.lfe_mix_level;
    let (speakers, count) = layout_speaker_list(src);
    if count == 0 {
        let n = usize::from(src.channels()).min(MAX_MIX_CHANNELS);
        if n == 1 {
            m[0][0] = 1.0;
            m[1][0] = 1.0;
        } else {
            for i in 0..n {
                m[i % 2][i] = 1.0;
            }
        }
        return n;
    }
    if src == ChannelLayout::Mono {
        m[0][0] = 1.0;
        m[1][0] = 1.0;
        return 1;
    }
    for (idx, &spk) in speakers[..count].iter().enumerate() {
        let (gl, gr) = match spk {
            Speaker::Fl | Speaker::Dl | Speaker::Bfl => (1.0, 0.0),
            Speaker::Fr | Speaker::Dr | Speaker::Bfr => (0.0, 1.0),
            Speaker::Fc | Speaker::Tfc | Speaker::Bfc => (c, c),
            Speaker::Flc => (c, 0.0),
            Speaker::Frc => (0.0, c),
            Speaker::Wl | Speaker::Tfl => (FRAC_1_SQRT_2, 0.0),
            Speaker::Wr | Speaker::Tfr => (0.0, FRAC_1_SQRT_2),
            Speaker::Bl | Speaker::Sl | Speaker::Sdl => (s, 0.0),
            Speaker::Br | Speaker::Sr | Speaker::Sdr => (0.0, s),
            Speaker::Tbl | Speaker::Tsl => (s * FRAC_1_SQRT_2, 0.0),
            Speaker::Tbr | Speaker::Tsr => (0.0, s * FRAC_1_SQRT_2),
            Speaker::Bc | Speaker::Tc | Speaker::Tbc => (s * FRAC_1_SQRT_2, s * FRAC_1_SQRT_2),
            Speaker::Lfe | Speaker::Lfe2 => (lfe, lfe),
            Speaker::Extra(bit) => {
                if bit % 2 == 0 {
                    (s * FRAC_1_SQRT_2, 0.0)
                } else {
                    (0.0, s * FRAC_1_SQRT_2)
                }
            }
        };
        m[0][idx] = gl;
        m[1][idx] = gr;
    }
    count
}

/// Returns the `FFmpeg` `libswresample` (`rematrix_maxval = 1.0`) L1 stereo downmix normalization
/// scale (`1 / max_row_abs_sum`) for `src` and `levels` (`1.0` for mono/stereo/2.1).
#[must_use]
pub fn stereo_downmix_norm(src: ChannelLayout, levels: DownmixLevels) -> f32 {
    let mut m = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];
    let src_ch = fill_stereo_unnormalized(src, levels.sanitized(), &mut m);
    let max_abs = stereo_matrix_max_row_abs_sum(&m, src_ch);
    if max_abs > 1.0 + 1e-6 {
        max_abs.recip()
    } else {
        1.0
    }
}

/// `FFmpeg` `libswresample` (`rematrix_maxval = 1.0`) L1-normalized ITU-R BS.775 downmix
/// coefficients into stereo `[L, R]`.
fn build_to_stereo(
    src: ChannelLayout,
    levels: DownmixLevels,
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) {
    let src_ch = fill_stereo_unnormalized(src, levels, m);
    let max_abs = stereo_matrix_max_row_abs_sum(m, src_ch);
    if max_abs > 1.0 + 1e-6 {
        let scale = max_abs.recip();
        for row in m.iter_mut().take(2) {
            for coeff in row.iter_mut().take(src_ch) {
                *coeff *= scale;
            }
        }
    }
}

/// Builds a mono downmix row by folding the stereo downmix equally (`0.5 * L + 0.5 * R`).
fn build_to_mono(src: ChannelLayout, levels: DownmixLevels, row: &mut [f32; MAX_MIX_CHANNELS]) {
    if src == ChannelLayout::Mono {
        row[0] = 1.0;
        return;
    }
    let mut stereo = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];
    build_to_stereo(src, levels, &mut stereo);
    let src_ch = usize::from(src.channels()).min(MAX_MIX_CHANNELS);
    for (i, dst) in row.iter_mut().enumerate().take(src_ch) {
        *dst = f32::midpoint(stereo[0][i], stereo[1][i]);
    }
}

/// Speaker positions for mapping `FFmpeg` source channels to WASAPI `WAVEFORMATEXTENSIBLE` slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Speaker {
    Fl,
    Fr,
    Fc,
    Lfe,
    Bl,
    Br,
    Flc,
    Frc,
    Bc,
    Sl,
    Sr,
    Tc,
    Tfl,
    Tfc,
    Tfr,
    Tbl,
    Tbc,
    Tbr,
    Dl,
    Dr,
    Wl,
    Wr,
    Sdl,
    Sdr,
    Lfe2,
    Tsl,
    Tsr,
    Bfc,
    Bfl,
    Bfr,
    Extra(u8),
}

fn bit_to_speaker(bit: u8) -> Speaker {
    match bit {
        0 => Speaker::Fl,
        1 => Speaker::Fr,
        2 => Speaker::Fc,
        3 => Speaker::Lfe,
        4 => Speaker::Bl,
        5 => Speaker::Br,
        6 => Speaker::Flc,
        7 => Speaker::Frc,
        8 => Speaker::Bc,
        9 => Speaker::Sl,
        10 => Speaker::Sr,
        11 => Speaker::Tc,
        12 => Speaker::Tfl,
        13 => Speaker::Tfc,
        14 => Speaker::Tfr,
        15 => Speaker::Tbl,
        16 => Speaker::Tbc,
        17 => Speaker::Tbr,
        29 => Speaker::Dl,
        30 => Speaker::Dr,
        31 => Speaker::Wl,
        32 => Speaker::Wr,
        33 => Speaker::Sdl,
        34 => Speaker::Sdr,
        35 => Speaker::Lfe2,
        36 => Speaker::Tsl,
        37 => Speaker::Tsr,
        38 => Speaker::Bfc,
        39 => Speaker::Bfl,
        40 => Speaker::Bfr,
        other => Speaker::Extra(other),
    }
}

fn layout_speaker_list(layout: ChannelLayout) -> ([Speaker; MAX_MIX_CHANNELS], usize) {
    let mut out = [Speaker::Extra(0); MAX_MIX_CHANNELS];
    let preset: &[Speaker] = match layout {
        ChannelLayout::Mono => &[Speaker::Fc],
        ChannelLayout::Stereo => &[Speaker::Fl, Speaker::Fr],
        ChannelLayout::Layout2Point1 => &[Speaker::Fl, Speaker::Fr, Speaker::Lfe],
        ChannelLayout::Layout3Point0 => &[Speaker::Fl, Speaker::Fr, Speaker::Fc],
        ChannelLayout::Quad => &[Speaker::Fl, Speaker::Fr, Speaker::Bl, Speaker::Br],
        ChannelLayout::Layout5Point0 => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Bl,
            Speaker::Br,
        ],
        ChannelLayout::Layout5Point1 => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Lfe,
            Speaker::Bl,
            Speaker::Br,
        ],
        ChannelLayout::Layout5Point1Side => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Lfe,
            Speaker::Sl,
            Speaker::Sr,
        ],
        ChannelLayout::Layout6Point1 => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Lfe,
            Speaker::Bc,
            Speaker::Sl,
            Speaker::Sr,
        ],
        ChannelLayout::Layout6Point1Back => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Lfe,
            Speaker::Bl,
            Speaker::Br,
            Speaker::Bc,
        ],
        ChannelLayout::Layout7Point1 => &[
            Speaker::Fl,
            Speaker::Fr,
            Speaker::Fc,
            Speaker::Lfe,
            Speaker::Bl,
            Speaker::Br,
            Speaker::Sl,
            Speaker::Sr,
        ],
        ChannelLayout::Mask { mask, channels } => {
            let limit = usize::from(channels).min(MAX_MIX_CHANNELS);
            let mut n = 0usize;
            let mut rem = mask;
            while rem != 0 && n < limit {
                #[allow(clippy::cast_possible_truncation)]
                let bit = rem.trailing_zeros() as u8;
                out[n] = bit_to_speaker(bit);
                n += 1;
                rem &= rem - 1;
            }
            return (out, n);
        }
        ChannelLayout::Custom(_) => &[],
    };
    let n = preset.len().min(MAX_MIX_CHANNELS);
    out[..n].copy_from_slice(&preset[..n]);
    (out, n)
}

fn find_speaker(speakers: &[Speaker], target: Speaker) -> Option<usize> {
    speakers.iter().position(|&s| s == target)
}

fn route_first_present(
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
    dst_speakers: &[Speaker],
    si: usize,
    candidates: &[(Speaker, f32)],
) {
    for &(spk, gain) in candidates {
        if let Some(di) = find_speaker(dst_speakers, spk) {
            m[di][si] += gain;
            return;
        }
    }
}

fn map_fallback_speaker(
    spk: Speaker,
    si: usize,
    dst_speakers: &[Speaker],
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) {
    let c = FRAC_1_SQRT_2;
    match spk {
        Speaker::Sl | Speaker::Sdl => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Bl, 1.0), (Speaker::Fl, c)]);
        }
        Speaker::Sr | Speaker::Sdr => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Br, 1.0), (Speaker::Fr, c)]);
        }
        Speaker::Bl => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Sl, 1.0), (Speaker::Fl, c)]);
        }
        Speaker::Br => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Sr, 1.0), (Speaker::Fr, c)]);
        }
        Speaker::Bc | Speaker::Tbc => route_surround_pair(
            m,
            dst_speakers,
            si,
            Speaker::Bl,
            Speaker::Br,
            Speaker::Fc,
            Speaker::Sl,
            Speaker::Sr,
        ),
        Speaker::Fc | Speaker::Tfc | Speaker::Bfc => {
            if let Some(fc) = find_speaker(dst_speakers, Speaker::Fc) {
                m[fc][si] += 1.0;
            } else {
                route_first_present(m, dst_speakers, si, &[(Speaker::Fl, c)]);
                route_first_present(m, dst_speakers, si, &[(Speaker::Fr, c)]);
            }
        }
        Speaker::Flc | Speaker::Wl | Speaker::Bfl | Speaker::Tfl => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Fl, c)]);
        }
        Speaker::Frc | Speaker::Wr | Speaker::Bfr | Speaker::Tfr => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Fr, c)]);
        }
        Speaker::Dl => route_first_present(m, dst_speakers, si, &[(Speaker::Fl, 1.0)]),
        Speaker::Dr => route_first_present(m, dst_speakers, si, &[(Speaker::Fr, 1.0)]),
        Speaker::Tbl => route_first_present(
            m,
            dst_speakers,
            si,
            &[(Speaker::Bl, c), (Speaker::Sl, c), (Speaker::Fl, c)],
        ),
        Speaker::Tbr => route_first_present(
            m,
            dst_speakers,
            si,
            &[(Speaker::Br, c), (Speaker::Sr, c), (Speaker::Fr, c)],
        ),
        Speaker::Tsl => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Sl, c), (Speaker::Bl, c)]);
        }
        Speaker::Tsr => {
            route_first_present(m, dst_speakers, si, &[(Speaker::Sr, c), (Speaker::Br, c)]);
        }
        Speaker::Tc => route_surround_pair(
            m,
            dst_speakers,
            si,
            Speaker::Tfl,
            Speaker::Tfr,
            Speaker::Fc,
            Speaker::Fl,
            Speaker::Fr,
        ),
        Speaker::Lfe2 => route_first_present(m, dst_speakers, si, &[(Speaker::Lfe, 1.0)]),
        Speaker::Lfe | Speaker::Fl | Speaker::Fr => {
            // LFE omitted if destination has no LFE channel (matches `FFmpeg` default).
        }
        Speaker::Extra(bit) => {
            let side = if bit % 2 == 0 {
                Speaker::Fl
            } else {
                Speaker::Fr
            };
            route_first_present(m, dst_speakers, si, &[(side, c)]);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn route_surround_pair(
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
    dst_speakers: &[Speaker],
    si: usize,
    primary_a: Speaker,
    primary_b: Speaker,
    center_fallback: Speaker,
    alt_a: Speaker,
    alt_b: Speaker,
) {
    let c = FRAC_1_SQRT_2;
    if let (Some(a), Some(b)) = (
        find_speaker(dst_speakers, primary_a),
        find_speaker(dst_speakers, primary_b),
    ) {
        m[a][si] += c;
        m[b][si] += c;
    } else if let (Some(a), Some(b)) = (
        find_speaker(dst_speakers, alt_a),
        find_speaker(dst_speakers, alt_b),
    ) && !(alt_a == Speaker::Fl && find_speaker(dst_speakers, center_fallback).is_some())
    {
        m[a][si] += c;
        m[b][si] += c;
    } else if let Some(d) = find_speaker(dst_speakers, center_fallback) {
        m[d][si] += 1.0;
    } else {
        route_first_present(m, dst_speakers, si, &[(Speaker::Fl, 0.5)]);
        route_first_present(m, dst_speakers, si, &[(Speaker::Fr, 0.5)]);
    }
}

/// Maps `src` onto a multichannel (`>= 3` ch) WASAPI `WAVEFORMATEXTENSIBLE` destination layout.
fn build_to_multichannel(
    src: ChannelLayout,
    dst: ChannelLayout,
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) {
    let (src_arr, src_len) = layout_speaker_list(src);
    let (dst_arr, dst_len) = layout_speaker_list(dst);
    let src_speakers = &src_arr[..src_len];
    let dst_speakers = &dst_arr[..dst_len];

    if src_speakers.is_empty() || dst_speakers.is_empty() {
        let src_ch = usize::from(src.channels()).min(MAX_MIX_CHANNELS);
        let dst_ch = usize::from(dst.channels()).min(MAX_MIX_CHANNELS);
        let n = src_ch.min(dst_ch);
        for (i, row) in m.iter_mut().enumerate().take(n) {
            row[i] = 1.0;
        }
        return;
    }

    // Mono source on multichannel device: route to FC if present, else FL + FR.
    if src == ChannelLayout::Mono {
        if let Some(fc) = find_speaker(dst_speakers, Speaker::Fc) {
            m[fc][0] = 1.0;
        } else {
            route_first_present(m, dst_speakers, 0, &[(Speaker::Fl, 1.0)]);
            route_first_present(m, dst_speakers, 0, &[(Speaker::Fr, 1.0)]);
        }
        return;
    }

    for (si, &spk) in src_speakers.iter().enumerate() {
        if let Some(di) = find_speaker(dst_speakers, spk) {
            m[di][si] = 1.0;
        } else {
            map_fallback_speaker(spk, si, dst_speakers, m);
        }
    }

    // Power-preserving (-3 dB / 1/sqrt(energy)) scaling whenever multiple source channels fold into
    // a single destination slot (e.g. 7.1 BL+SL -> 5.1 SL, or 7.1.4 TFL+FL -> 7.1 FL).
    for row in m.iter_mut().take(dst_len) {
        let row_energy: f32 = row.iter().take(src_len).map(|&v| v * v).sum();
        if row_energy > 1.0 + 1e-6 {
            let scale = row_energy.sqrt().recip();
            for coeff in row.iter_mut().take(src_len) {
                *coeff *= scale;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_LAYOUTS: [ChannelLayout; 11] = [
        ChannelLayout::Mono,
        ChannelLayout::Stereo,
        ChannelLayout::Layout2Point1,
        ChannelLayout::Layout3Point0,
        ChannelLayout::Quad,
        ChannelLayout::Layout5Point0,
        ChannelLayout::Layout5Point1,
        ChannelLayout::Layout5Point1Side,
        ChannelLayout::Layout6Point1,
        ChannelLayout::Layout6Point1Back,
        ChannelLayout::Layout7Point1,
    ];

    #[test]
    fn ffmpeg_mask_parsing_and_fallback() {
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_MONO, 1),
            ChannelLayout::Mono
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_STEREO, 2),
            ChannelLayout::Stereo
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_2POINT1, 3),
            ChannelLayout::Layout2Point1
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_3POINT0, 3),
            ChannelLayout::Layout3Point0
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_QUAD, 4),
            ChannelLayout::Quad
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_5POINT0_BACK, 5),
            ChannelLayout::Layout5Point0
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_5POINT0_SIDE, 5),
            ChannelLayout::Layout5Point0
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_5POINT1_BACK, 6),
            ChannelLayout::Layout5Point1
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_5POINT1_SIDE, 6),
            ChannelLayout::Layout5Point1Side
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_6POINT1, 7),
            ChannelLayout::Layout6Point1
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_6POINT1_BACK, 7),
            ChannelLayout::Layout6Point1Back
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_7POINT1, 8),
            ChannelLayout::Layout7Point1
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_4POINT0, 4),
            ChannelLayout::Mask {
                mask: MASK_4POINT0,
                channels: 4
            }
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(MASK_7POINT1POINT4, 12),
            ChannelLayout::Mask {
                mask: MASK_7POINT1POINT4,
                channels: 12
            }
        );
        // Unknown mask falls back to channel count.
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(0, 6),
            ChannelLayout::Layout5Point1Side
        );
        assert_eq!(
            ChannelLayout::from_ffmpeg_mask(0, 8),
            ChannelLayout::Layout7Point1
        );
    }

    #[test]
    fn downmix_to_stereo_preserves_power_and_never_clips() {
        let c = FRAC_1_SQRT_2;
        let norm_51 = (1.0 + std::f32::consts::SQRT_2).recip();
        let c_51 = c * norm_51;

        for layout in [
            ChannelLayout::Layout5Point1,
            ChannelLayout::Layout5Point1Side,
        ] {
            let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
            assert!(!mixer.needs_limiter());
            assert!((mixer.coeff(0, 0) - norm_51).abs() < 1e-6);
            assert!((mixer.coeff(1, 1) - norm_51).abs() < 1e-6);
            // Center equal on L and R.
            assert!((mixer.coeff(0, 2) - c_51).abs() < 1e-6);
            assert!((mixer.coeff(1, 2) - c_51).abs() < 1e-6);
            assert!((mixer.coeff(0, 2) - mixer.coeff(1, 2)).abs() < 1e-7);
            // LFE omitted (0.0).
            assert_eq!(mixer.coeff(0, 3), 0.0);
            assert_eq!(mixer.coeff(1, 3), 0.0);
            // Surrounds balanced L vs R.
            assert!((mixer.coeff(0, 4) - c_51).abs() < 1e-6);
            assert!((mixer.coeff(1, 5) - c_51).abs() < 1e-6);
            assert_eq!(mixer.coeff(0, 5), 0.0);
            assert_eq!(mixer.coeff(1, 4), 0.0);

            // Centre-only dialogue signal plays identically on L & R at swresample level.
            let fc_only = [0.0f32, 0.0, 0.5, 0.0, 0.0, 0.0];
            let mut out = [0.0f32; 2];
            let mut g = 1.0;
            mixer.mix_frames(&fc_only, &mut out, &mut g, 0.0);
            assert!((out[0] - out[1]).abs() < 1e-7);
            assert!(
                (out[0] - 0.5 * c_51).abs() < 1e-6,
                "dialogue must match swresample normalized level, got {}",
                out[0]
            );
        }

        // Every layout -> Stereo and Mono must never clip on worst-case full-scale coherent input.
        for layout in ALL_LAYOUTS {
            for target in [ChannelLayout::Stereo, ChannelLayout::Mono] {
                let mixer = ChannelMixer::new(layout, target);
                let src = vec![1.0f32; usize::from(layout.channels())];
                let mut dst = vec![0.0f32; usize::from(target.channels())];
                let mut g = 1.0;
                mixer.mix_frames(&src, &mut dst, &mut g, 0.0);
                for &s in &dst {
                    assert!(
                        s.abs() <= 1.0 + 1e-6,
                        "{layout:?} -> {target:?} clipped: {s}"
                    );
                }
            }
        }
    }

    fn swresample_expected_rows(layout: ChannelLayout) -> Vec<(f32, f32)> {
        let c = FRAC_1_SQRT_2;
        let s30 = (1.0 + c).recip();
        let s51 = (1.0 + 2.0 * c).recip();
        let s61 = (1.5 + 2.0 * c).recip();
        let s71 = (1.0 + 3.0 * c).recip();

        match layout {
            ChannelLayout::Mono => vec![(1.0, 1.0)],
            ChannelLayout::Stereo => vec![(1.0, 0.0), (0.0, 1.0)],

            ChannelLayout::Layout2Point1 => vec![(1.0, 0.0), (0.0, 1.0), (0.0, 0.0)],

            ChannelLayout::Layout3Point0 => vec![(s30, 0.0), (0.0, s30), (c * s30, c * s30)],

            ChannelLayout::Quad => vec![(s30, 0.0), (0.0, s30), (c * s30, 0.0), (0.0, c * s30)],

            ChannelLayout::Layout5Point0 => vec![
                (s51, 0.0),
                (0.0, s51),
                (c * s51, c * s51),
                (c * s51, 0.0),
                (0.0, c * s51),
            ],

            ChannelLayout::Layout5Point1 | ChannelLayout::Layout5Point1Side => vec![
                (s51, 0.0),
                (0.0, s51),
                (c * s51, c * s51),
                (0.0, 0.0),
                (c * s51, 0.0),
                (0.0, c * s51),
            ],

            ChannelLayout::Layout6Point1 => vec![
                (s61, 0.0),
                (0.0, s61),
                (c * s61, c * s61),
                (0.0, 0.0),
                (0.5 * s61, 0.5 * s61),
                (c * s61, 0.0),
                (0.0, c * s61),
            ],

            ChannelLayout::Layout6Point1Back => vec![
                (s61, 0.0),
                (0.0, s61),
                (c * s61, c * s61),
                (0.0, 0.0),
                (c * s61, 0.0),
                (0.0, c * s61),
                (0.5 * s61, 0.5 * s61),
            ],

            ChannelLayout::Layout7Point1 => vec![
                (s71, 0.0),
                (0.0, s71),
                (c * s71, c * s71),
                (0.0, 0.0),
                (c * s71, 0.0),
                (0.0, c * s71),
                (c * s71, 0.0),
                (0.0, c * s71),
            ],

            ChannelLayout::Mask { .. } | ChannelLayout::Custom(_) => Vec::new(),
        }
    }

    #[test]
    fn per_layout_single_channel_isolation_and_no_silent_output_guard() {
        for layout in ALL_LAYOUTS {
            let expected = swresample_expected_rows(layout);
            let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
            let ch = usize::from(layout.channels());
            assert_eq!(ch, expected.len());
            for (si, &(exp_l, exp_r)) in expected.iter().enumerate() {
                let mut src = vec![0.0f32; ch];
                src[si] = 0.5;
                let mut out = [0.0f32; 2];
                let mut g = 1.0;
                mixer.mix_frames(&src, &mut out, &mut g, 0.0);
                assert!(
                    (out[0] - 0.5 * exp_l).abs() < 1e-6 && (out[1] - 0.5 * exp_r).abs() < 1e-6,
                    "{layout:?} ch {si}: got {out:?}, expected ({}, {})",
                    0.5 * exp_l,
                    0.5 * exp_r
                );
            }

            // No-output-channel-silent guard: feeding active signal on all channels must produce
            // non-zero, balanced output on BOTH Left and Right.
            let active = vec![0.25f32; ch];
            let mut out = [0.0f32; 2];
            let mut g = 1.0;
            mixer.mix_frames(&active, &mut out, &mut g, 0.0);
            assert!(out[0].abs() > 0.05, "{layout:?}: left channel silent!");
            assert!(out[1].abs() > 0.05, "{layout:?}: right channel silent!");
            assert!(
                (out[0] - out[1]).abs() < 1e-6,
                "{layout:?}: L/R imbalance on equal input: {out:?}"
            );
        }
    }

    #[test]
    fn surround_51_sine_per_channel_rms_and_balance() {
        const SR: usize = 48_000;
        const FRAMES: usize = SR / 10; // 100 ms
        // Distinct mutually orthogonal frequencies per channel so power sums cleanly:
        // FL=220, FR=330, FC=440, LFE=60, SL=550, SR=660 Hz at amplitude 0.25.
        let freqs = [220.0f64, 330.0, 440.0, 60.0, 550.0, 660.0];
        let amp = 0.25f64;
        let mut src = vec![0.0f32; FRAMES * 6];
        for f in 0..FRAMES {
            let t = f as f64 / SR as f64;
            for (ch, &freq) in freqs.iter().enumerate() {
                #[allow(clippy::cast_possible_truncation)]
                {
                    src[f * 6 + ch] = (amp * (2.0 * std::f64::consts::PI * freq * t).sin()) as f32;
                }
            }
        }

        let norm_51 = 1.0 / (1.0 + std::f64::consts::SQRT_2);
        for layout in [
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Layout5Point1,
        ] {
            let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
            let mut dst = vec![0.0f32; FRAMES * 2];
            let mut g = 1.0;
            mixer.mix_frames(&src, &mut dst, &mut g, 0.0);

            let (mut left_sq, mut right_sq) = (0.0f64, 0.0f64);
            let (mut nz_left, mut nz_right) = (0usize, 0usize);
            for &[l, r] in dst.as_chunks::<2>().0 {
                if l != 0.0 {
                    nz_left += 1;
                }
                if r != 0.0 {
                    nz_right += 1;
                }
                left_sq += f64::from(l) * f64::from(l);
                right_sq += f64::from(r) * f64::from(r);
            }
            assert!(
                nz_left > FRAMES * 9 / 10,
                "left channel mostly silent: {nz_left}"
            );
            assert!(
                nz_right > FRAMES * 9 / 10,
                "right channel mostly silent: {nz_right}"
            );

            let rms_left = (left_sq / FRAMES as f64).sqrt();
            let rms_right = (right_sq / FRAMES as f64).sqrt();
            // Expected libswresample normalized RMS: amp / (1 + sqrt(2)).
            let expected_rms = amp * norm_51;
            let left_err_db = 20.0 * (rms_left / expected_rms).log10();
            let right_err_db = 20.0 * (rms_right / expected_rms).log10();
            let lr_imbalance_db = 20.0 * (rms_left / rms_right).log10().abs();
            assert!(
                left_err_db.abs() < 0.1,
                "{layout:?} L RMS {rms_left:.4} ({left_err_db:+.2} dB vs swresample {expected_rms:.4})"
            );
            assert!(
                right_err_db.abs() < 0.1,
                "{layout:?} R RMS {rms_right:.4} ({right_err_db:+.2} dB vs swresample {expected_rms:.4})"
            );
            assert!(
                lr_imbalance_db < 0.05,
                "{layout:?} L-R imbalance {lr_imbalance_db:.3} dB"
            );
        }
    }

    #[test]
    fn loudness_parity_on_51_fixture_matches_swresample() {
        const SR: usize = 48_000;
        const FRAMES: usize = SR; // 1.0 s dialogue + music bed fixture
        let mut src = vec![0.0f32; FRAMES * 6];
        for f in 0..FRAMES {
            let t = f as f64 / SR as f64;
            let tau = 2.0 * std::f64::consts::PI;
            #[allow(clippy::cast_possible_truncation)]
            {
                // Dialogue-heavy FC + stereo music + surround ambience + hot LFE.
                src[f * 6] = (0.35 * (tau * 220.0 * t).sin()) as f32;
                src[f * 6 + 1] = (0.33 * (tau * 277.0 * t).sin()) as f32;
                src[f * 6 + 2] = (0.50 * (tau * 440.0 * t).sin()) as f32;
                src[f * 6 + 3] = (0.80 * (tau * 55.0 * t).sin()) as f32;
                src[f * 6 + 4] = (0.20 * (tau * 550.0 * t).sin()) as f32;
                src[f * 6 + 5] = (0.20 * (tau * 660.0 * t).sin()) as f32;
            }
        }

        let norm = 1.0 / (1.0 + std::f64::consts::SQRT_2);
        let c = std::f64::consts::FRAC_1_SQRT_2 * norm;
        let mut ref_sq = 0.0f64;
        for frame in src.as_chunks::<6>().0 {
            let rl = f64::from(frame[0]) * norm + f64::from(frame[2]) * c + f64::from(frame[4]) * c;
            let rr = f64::from(frame[1]) * norm + f64::from(frame[2]) * c + f64::from(frame[5]) * c;
            ref_sq += f64::midpoint(rl * rl, rr * rr);
        }
        let ref_dbfs = 10.0 * (ref_sq / FRAMES as f64).log10();

        let mixer = ChannelMixer::new(ChannelLayout::Layout5Point1Side, ChannelLayout::Stereo);
        let mut dst = vec![0.0f32; FRAMES * 2];
        let mut g = 1.0;
        mixer.mix_frames(&src, &mut dst, &mut g, 0.0);

        let mut out_sq = 0.0f64;
        let mut peak = 0.0f32;
        for &[l, r] in dst.as_chunks::<2>().0 {
            peak = peak.max(l.abs()).max(r.abs());
            out_sq += f64::midpoint(f64::from(l) * f64::from(l), f64::from(r) * f64::from(r));
        }
        let out_dbfs = 10.0 * (out_sq / FRAMES as f64).log10();
        assert!(peak <= 1.0, "clipped at {peak}");
        assert!(
            (out_dbfs - ref_dbfs).abs() < 0.01,
            "loudness {out_dbfs:.3} dBFS vs swresample ref {ref_dbfs:.3} dBFS"
        );
    }

    #[test]
    fn endpoint_negotiation_and_spatial_off_fallback() {
        // Stereo endpoints ALWAYS negotiate Stereo regardless of mask quirks.
        assert_eq!(negotiate_endpoint_layout(2, None), ChannelLayout::Stereo);
        assert_eq!(negotiate_endpoint_layout(2, Some(0)), ChannelLayout::Stereo);
        assert_eq!(
            negotiate_endpoint_layout(2, Some(ChannelLayout::Stereo.wasapi_channel_mask())),
            ChannelLayout::Stereo
        );
        assert_eq!(
            negotiate_endpoint_layout(
                2,
                Some(ChannelLayout::Layout5Point1Side.wasapi_channel_mask())
            ),
            ChannelLayout::Stereo
        );
        // Mono endpoint.
        assert_eq!(negotiate_endpoint_layout(1, None), ChannelLayout::Mono);
        // Multichannel endpoints preserve WASAPI channel mask.
        assert_eq!(
            negotiate_endpoint_layout(6, Some(ChannelLayout::Layout5Point1.wasapi_channel_mask())),
            ChannelLayout::Layout5Point1
        );
        assert_eq!(
            negotiate_endpoint_layout(
                6,
                Some(ChannelLayout::Layout5Point1Side.wasapi_channel_mask())
            ),
            ChannelLayout::Layout5Point1Side
        );
        assert_eq!(
            negotiate_endpoint_layout(6, Some(0)),
            ChannelLayout::Layout5Point1Side
        );
        assert_eq!(
            negotiate_endpoint_layout(8, Some(ChannelLayout::Layout7Point1.wasapi_channel_mask())),
            ChannelLayout::Layout7Point1
        );

        // Windows Spatial Sound OFF: GetMaxDynamicObjectCount returns 0 even when
        // GetNativeStaticObjectTypeMask advertises a 7.1 bed -> MUST fall back to WASAPI!
        let full_71_mask = spatial_object_mask(SPATIAL_BED_7POINT1);
        assert_eq!(
            select_spatial_bed_with_dynamic_count(
                ChannelLayout::Layout5Point1Side,
                true,
                full_71_mask,
                0
            ),
            SpatialAudioDecision::FallbackStandardWasapi
        );
        // Windows Spatial Sound ON (e.g. Windows Sonic = 128, Dolby Atmos = 20) -> UseSpatial.
        assert!(matches!(
            select_spatial_bed_with_dynamic_count(
                ChannelLayout::Layout5Point1Side,
                true,
                full_71_mask,
                20
            ),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout5Point1Side,
                ..
            }
        ));
    }

    #[test]
    fn passthrough_channel_order_ffmpeg_to_wasapi() {
        // 5.1(side) -> 7.1: SL/SR map to WASAPI 7.1 indices 6 & 7 (BL/BR at 4 & 5 stay 0.0).
        let m_side_to_71 = ChannelMixer::new(
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Layout7Point1,
        );
        let mut out = [0.0f32; 8];
        let mut g = 1.0;
        m_side_to_71.mix_frames(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6], &mut out, &mut g, 0.0);
        assert_eq!(out, [0.1, 0.2, 0.3, 0.4, 0.0, 0.0, 0.5, 0.6]);

        // 5.1(back) -> 7.1: BL/BR map to WASAPI 7.1 indices 4 & 5 (SL/SR at 6 & 7 stay 0.0).
        let m_back_to_71 =
            ChannelMixer::new(ChannelLayout::Layout5Point1, ChannelLayout::Layout7Point1);
        m_back_to_71.mix_frames(&[0.1, 0.2, 0.3, 0.4, 0.5, 0.6], &mut out, &mut g, 0.0);
        assert_eq!(out, [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.0, 0.0]);

        // 5.1(side) -> 5.1(back) device: 1:1 identity fast path!
        let m_side_to_back = ChannelMixer::new(
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Layout5Point1,
        );
        assert!(m_side_to_back.is_identity());

        // 6.1 -> 7.1: BC splits equally to BL(4) & BR(5), SL(5)->6, SR(6)->7.
        let m_61_to_71 =
            ChannelMixer::new(ChannelLayout::Layout6Point1, ChannelLayout::Layout7Point1);
        m_61_to_71.mix_frames(&[0.1, 0.2, 0.3, 0.4, 1.0, 0.5, 0.6], &mut out, &mut g, 0.0);
        assert!((out[4] - FRAC_1_SQRT_2).abs() < 1e-6);
        assert!((out[5] - FRAC_1_SQRT_2).abs() < 1e-6);
        assert_eq!(out[6], 0.5);
        assert_eq!(out[7], 0.6);

        // 2.1 -> 5.1: LFE lands at index 3, FC (index 2) stays 0.0.
        let m_21_to_51 =
            ChannelMixer::new(ChannelLayout::Layout2Point1, ChannelLayout::Layout5Point1);
        let mut out6 = [0.0f32; 6];
        m_21_to_51.mix_frames(&[0.1, 0.2, 0.9], &mut out6, &mut g, 0.0);
        assert_eq!(out6, [0.1, 0.2, 0.0, 0.9, 0.0, 0.0]);

        // Quad -> 5.1: BL/BR land at indices 4 & 5.
        let m_quad_to_51 = ChannelMixer::new(ChannelLayout::Quad, ChannelLayout::Layout5Point1);
        m_quad_to_51.mix_frames(&[0.1, 0.2, 0.5, 0.6], &mut out6, &mut g, 0.0);
        assert_eq!(out6, [0.1, 0.2, 0.0, 0.0, 0.5, 0.6]);

        // 5.0 -> 5.1: LFE (index 3) stays 0.0, BL/BR land at 4 & 5.
        let m_50_to_51 =
            ChannelMixer::new(ChannelLayout::Layout5Point0, ChannelLayout::Layout5Point1);
        m_50_to_51.mix_frames(&[0.1, 0.2, 0.3, 0.5, 0.6], &mut out6, &mut g, 0.0);
        assert_eq!(out6, [0.1, 0.2, 0.3, 0.0, 0.5, 0.6]);

        // Equal matching layouts are identity (zero-cost fast path).
        for layout in ALL_LAYOUTS {
            let m = ChannelMixer::new(layout, layout);
            assert!(m.is_identity(), "{layout:?} -> {layout:?} must be identity");
        }
    }

    #[test]
    fn spatial_audio_policy_and_fallback() {
        let full_71_mask = spatial_object_mask(SPATIAL_BED_7POINT1);
        let mask_51_side = spatial_object_mask(SPATIAL_BED_5POINT1_SIDE);

        // Enabled + 5.1(side) + Windows Sonic/Atmos 7.1 native mask -> uses 5.1(side) bed.
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout5Point1Side, true, full_71_mask),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout5Point1Side,
                object_types: SPATIAL_BED_5POINT1_SIDE,
                object_mask: mask_51_side,
            }
        );

        // Disabled by user setting -> always falls back to standard WASAPI.
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout5Point1Side, false, full_71_mask),
            SpatialAudioDecision::FallbackStandardWasapi
        );

        // Stereo source -> never activates spatial audio even when enabled.
        assert_eq!(
            select_spatial_bed(ChannelLayout::Stereo, true, full_71_mask),
            SpatialAudioDecision::FallbackStandardWasapi
        );

        // Endpoint without spatial audio enabled (mask == 0) -> falls back gracefully.
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout7Point1, true, 0),
            SpatialAudioDecision::FallbackStandardWasapi
        );

        // 6.1 on a 7.1-only spatial endpoint (no BackCenter) -> promotes cleanly to 7.1 bed.
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout6Point1, true, full_71_mask),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout7Point1,
                object_types: SPATIAL_BED_7POINT1,
                object_mask: full_71_mask,
            }
        );

        // Windows SpatialAudioClient.h exact BackCenter bit is 1<<17 (NOT 1<<16 BottomBackRight).
        assert_eq!(SPATIAL_OBJ_BACK_CENTER, 1 << 17);
        let mask_61 = spatial_object_mask(SPATIAL_BED_6POINT1);
        let mask_61_back = spatial_object_mask(SPATIAL_BED_6POINT1_BACK);
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout6Point1, true, mask_61),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout6Point1,
                object_types: SPATIAL_BED_6POINT1,
                object_mask: mask_61,
            }
        );
        assert_eq!(
            select_spatial_bed(ChannelLayout::Layout6Point1Back, true, mask_61_back),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout6Point1Back,
                object_types: SPATIAL_BED_6POINT1_BACK,
                object_mask: mask_61_back,
            }
        );

        // 7.1.4 spatial bed selection & fallback to 7.1 when heights are absent.
        let layout_714 = ChannelLayout::from_ffmpeg_mask(MASK_7POINT1POINT4, 12);
        let mask_714 = spatial_object_mask(SPATIAL_BED_7POINT1POINT4);
        assert_eq!(
            select_spatial_bed(layout_714, true, mask_714),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Mask {
                    mask: MASK_7POINT1POINT4,
                    channels: 12,
                },
                object_types: SPATIAL_BED_7POINT1POINT4,
                object_mask: mask_714,
            }
        );
        assert_eq!(
            select_spatial_bed(layout_714, true, full_71_mask),
            SpatialAudioDecision::UseSpatial {
                bed_layout: ChannelLayout::Layout7Point1,
                object_types: SPATIAL_BED_7POINT1,
                object_mask: full_71_mask,
            }
        );
    }

    #[test]
    fn universal_bitmask_layouts_61back_and_surround_folding() {
        let mut g = 1.0f32;

        // 4.0 (FL|FR|FC|BC = 0x107) must NEVER collapse into Quad (FL|FR|BL|BR).
        // Index 2 is FC (centered dialogue -> equal L & R!), index 3 is BC (also centered).
        let layout_40 = ChannelLayout::from_ffmpeg_mask(MASK_4POINT0, 4);
        assert_ne!(layout_40, ChannelLayout::Quad);
        let m40 = ChannelMixer::new(layout_40, ChannelLayout::Stereo);
        let mut out = [0.0f32; 2];
        m40.mix_frames(&[0.0, 0.0, 0.5, 0.0], &mut out, &mut g, 0.0);
        assert!(
            (out[0] - out[1]).abs() < 1e-6 && out[0] > 0.15,
            "4.0 FC dialogue must center equally on L & R, got {out:?}"
        );
        m40.mix_frames(&[0.0, 0.0, 0.0, 0.5], &mut out, &mut g, 0.0);
        assert!(
            (out[0] - out[1]).abs() < 1e-6 && out[0] > 0.1,
            "4.0 BC surround must center equally on L & R, got {out:?}"
        );

        // 6.1(back) vs 6.1 distinct speaker slot pass-through to 7.1 (keep signal below 0.95 soft-knee).
        let mut out8 = [0.0f32; 8];
        let m_61b_to_71 = ChannelMixer::new(
            ChannelLayout::Layout6Point1Back,
            ChannelLayout::Layout7Point1,
        );
        m_61b_to_71.mix_frames(
            &[0.1, 0.2, 0.3, 0.4, 0.25, 0.3, 0.5],
            &mut out8,
            &mut g,
            0.0,
        );
        // BL(4) gets (0.25 + 0.5 * FRAC_1_SQRT_2) * 1/sqrt(1.5); SL(6)/SR(7) stay 0.0!
        let s15 = 1.5f32.sqrt().recip();
        assert!((out8[4] - (0.25 + 0.5 * FRAC_1_SQRT_2) * s15).abs() < 1e-5);
        assert!((out8[5] - (0.3 + 0.5 * FRAC_1_SQRT_2) * s15).abs() < 1e-5);
        assert_eq!(out8[6], 0.0);
        assert_eq!(out8[7], 0.0);

        // 7.1 -> 5.1(side) folds BL+SL with power-preserving -3 dB (FRAC_1_SQRT_2), not +6 dB (2.0).
        let m_71_to_51 = ChannelMixer::new(
            ChannelLayout::Layout7Point1,
            ChannelLayout::Layout5Point1Side,
        );
        let mut out6 = [0.0f32; 6];
        m_71_to_51.mix_frames(
            &[0.0, 0.0, 0.0, 0.0, 0.5, 0.0, 0.5, 0.0],
            &mut out6,
            &mut g,
            0.0,
        );
        assert!((out6[4] - FRAC_1_SQRT_2).abs() < 1e-5);
        // Single active surround channel -> 0.5 * FRAC_1_SQRT_2.
        m_71_to_51.mix_frames(
            &[0.5, 0.5, 0.0, 0.0, 0.5, 0.0, 0.0, 0.0],
            &mut out6,
            &mut g,
            0.0,
        );
        assert!((out6[4] - 0.5 * FRAC_1_SQRT_2).abs() < 1e-5);

        // Exhaustive layout sweep: 1.0, 2.0, 2.1, 3.0, 3.1, 4.0, Quad, 4.1, 5.0, 5.1, 5.1(side),
        // 6.0, 6.1, 6.1(back), 7.0, 7.1, 7.1(wide), 7.1.4, and 22.2 (24ch).
        let mask_22_2: u64 = ((1u64 << 18) - 1)
            | CH_LOW_FREQUENCY_2
            | CH_TOP_SIDE_LEFT
            | CH_TOP_SIDE_RIGHT
            | CH_BOTTOM_FRONT_CENTER
            | CH_BOTTOM_FRONT_LEFT
            | CH_BOTTOM_FRONT_RIGHT;
        let masks = [
            (MASK_MONO, 1u16),
            (MASK_STEREO, 2),
            (MASK_2POINT1, 3),
            (MASK_3POINT0, 3),
            (MASK_3POINT1, 4),
            (MASK_4POINT0, 4),
            (MASK_QUAD, 4),
            (MASK_4POINT1, 5),
            (MASK_5POINT0_SIDE, 5),
            (MASK_5POINT1_BACK, 6),
            (MASK_5POINT1_SIDE, 6),
            (MASK_6POINT0, 6),
            (MASK_6POINT1, 7),
            (MASK_6POINT1_BACK, 7),
            (MASK_7POINT0, 7),
            (MASK_7POINT1, 8),
            (MASK_7POINT1_WIDE, 8),
            (MASK_7POINT1POINT4, 12),
            (mask_22_2, 24),
        ];
        for (mask, ch) in masks {
            let layout = ChannelLayout::from_ffmpeg_mask(mask, ch);
            assert_eq!(layout.channels(), ch);
            let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
            let src = vec![0.4f32; usize::from(ch)];
            let mut dst = [0.0f32; 2];
            mixer.mix_frames(&src, &mut dst, &mut g, 0.0);
            assert!(
                dst[0].is_finite()
                    && dst[1].is_finite()
                    && dst[0].abs() <= 1.0
                    && dst[1].abs() <= 1.0,
                "layout mask {mask:#x} ({ch}ch) produced invalid/clipped stereo {dst:?}"
            );
            assert!(dst[0].abs() > 0.05 && dst[1].abs() > 0.05);
        }

        // Spatial bed gain for 5.1 must equal L1 swresample norm (1 / (1 + sqrt(2))) for Atmos/Off
        // and trim by FRAC_1_SQRT_2 for 128-dynamic Windows Sonic, while preserving Stereo/Mono 1.0.
        let g51 = spatial_bed_gain(ChannelLayout::Layout5Point1Side);
        let expected_51 = (1.0 + std::f32::consts::SQRT_2).recip();
        assert!((g51 - expected_51).abs() < 1e-6);
        assert!((spatial_bed_gain(ChannelLayout::Stereo) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn spatial_bed_gain_equal_loudness_across_modes_and_layouts() {
        let default = DownmixLevels::default();
        let eac3 = DownmixLevels {
            center_mix_level: 10.0f32.powf(-4.5 / 20.0),
            surround_mix_level: 0.5,
            lfe_mix_level: 0.0,
        };
        let layout_714 = ChannelLayout::from_ffmpeg_mask(MASK_7POINT1POINT4, 12);

        for layout in [
            ChannelLayout::Layout5Point1,
            ChannelLayout::Layout5Point1Side,
            ChannelLayout::Layout6Point1,
            ChannelLayout::Layout6Point1Back,
            ChannelLayout::Layout7Point1,
            layout_714,
        ] {
            for levels in [default, eac3] {
                let stereo_norm = stereo_downmix_norm(layout, levels);
                let atmos_spk = spatial_bed_gain_for_client(layout, levels, 0);
                let atmos_hp = spatial_bed_gain_for_client(layout, levels, 116);
                let sonic = spatial_bed_gain_for_client(layout, levels, 128);

                assert!((atmos_spk - stereo_norm).abs() < 1e-6);
                assert!((atmos_hp - stereo_norm).abs() < 1e-6);
                assert!((sonic - stereo_norm * FRAC_1_SQRT_2).abs() < 1e-6);
            }
        }

        for stereo_or_mono in [
            ChannelLayout::Mono,
            ChannelLayout::Stereo,
            ChannelLayout::Layout2Point1,
        ] {
            for max_dyn in [0u32, 116, 128] {
                assert!(
                    (spatial_bed_gain_for_client(stereo_or_mono, eac3, max_dyn) - 1.0).abs() < 1e-6
                );
            }
        }
    }

    #[test]
    fn endpoint_stereo_downmix_to_8ch_bed_matches_stereo_and_zeroes_surrounds() {
        const FRAMES: usize = 4_096;
        let eac3 = DownmixLevels {
            center_mix_level: 10.0f32.powf(-4.5 / 20.0),
            surround_mix_level: 0.5,
            lfe_mix_level: 0.0,
        };
        for levels in [DownmixLevels::default(), eac3] {
            for src in [
                ChannelLayout::Layout5Point1Side,
                ChannelLayout::Layout5Point1,
                ChannelLayout::Layout7Point1,
            ] {
                let stereo = ChannelMixer::new_with_downmix(src, ChannelLayout::Stereo, levels);
                let bed_8ch = ChannelMixer::new_stereo_downmix_to_layout(
                    src,
                    ChannelLayout::Layout7Point1,
                    levels,
                );
                let bed_6ch = ChannelMixer::new_stereo_downmix_to_layout(
                    src,
                    ChannelLayout::Layout5Point1,
                    levels,
                );
                assert!(!bed_8ch.is_identity());
                assert!(!bed_8ch.needs_limiter());

                let ch = usize::from(src.channels());
                for si in 0..ch {
                    assert!((bed_8ch.coeff(0, si) - stereo.coeff(0, si)).abs() < 1e-6);
                    assert!((bed_8ch.coeff(1, si) - stereo.coeff(1, si)).abs() < 1e-6);
                    assert!((bed_6ch.coeff(0, si) - stereo.coeff(0, si)).abs() < 1e-6);
                    assert!((bed_6ch.coeff(1, si) - stereo.coeff(1, si)).abs() < 1e-6);
                    for di in 2..8 {
                        assert_eq!(bed_8ch.coeff(di, si), 0.0);
                    }
                    for di in 2..6 {
                        assert_eq!(bed_6ch.coeff(di, si), 0.0);
                    }
                }

                // Exact L/R coefficient symmetry for FL/FR, FC, SL/SR, BL/BR.
                assert!((bed_8ch.coeff(0, 0) - bed_8ch.coeff(1, 1)).abs() < 1e-6);
                assert!((bed_8ch.coeff(0, 2) - bed_8ch.coeff(1, 2)).abs() < 1e-6);
                assert!((bed_8ch.coeff(0, 4) - bed_8ch.coeff(1, 5)).abs() < 1e-6);
                if ch == 8 {
                    assert!((bed_8ch.coeff(0, 6) - bed_8ch.coeff(1, 7)).abs() < 1e-6);
                }

                // Balanced symmetric stimulus yields identical RMS on FL/FR and 0 on 2..8.
                let mut pcm = vec![0.0f32; FRAMES * ch];
                for f in 0..FRAMES {
                    let s = (2.0 * std::f32::consts::PI * 440.0 * f as f32 / 48_000.0).sin() * 0.4;
                    pcm[f * ch] = s;
                    pcm[f * ch + 1] = s;
                    pcm[f * ch + 2] = s * 0.8;
                    pcm[f * ch + 3] = s * 0.5;
                    pcm[f * ch + 4] = s * 0.6;
                    pcm[f * ch + 5] = s * 0.6;
                    if ch == 8 {
                        pcm[f * ch + 6] = s * 0.5;
                        pcm[f * ch + 7] = s * 0.5;
                    }
                }
                let mut out2 = vec![0.0f32; FRAMES * 2];
                let mut out8 = vec![0.0f32; FRAMES * 8];
                let (mut g2, mut g8) = (1.0f32, 1.0f32);
                stereo.mix_frames(&pcm, &mut out2, &mut g2, 0.0);
                bed_8ch.mix_frames(&pcm, &mut out8, &mut g8, 0.0);
                for f in 0..FRAMES {
                    assert!((out8[f * 8] - out2[f * 2]).abs() < 1e-6);
                    assert!((out8[f * 8 + 1] - out2[f * 2 + 1]).abs() < 1e-6);
                    assert!((out8[f * 8] - out8[f * 8 + 1]).abs() < 1e-6);
                    assert_eq!(&out8[f * 8 + 2..f * 8 + 8], &[0.0; 6]);
                }
            }
        }
    }
}
