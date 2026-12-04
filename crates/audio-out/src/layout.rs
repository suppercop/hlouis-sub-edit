//! Channel layouts, ITU/`FFmpeg` layout-aware downmix matrices, WASAPI `WAVEFORMATEXTENSIBLE`
//! pass-through channel mapping, and Windows spatial audio bed selection.
//!
//! All math in this module is pure Rust with zero heap allocation on the audio thread.

use std::f32::consts::FRAC_1_SQRT_2;

/// Maximum channel count supported by the stack-allocated matrix mixer (covers up to 7.1).
pub const MAX_MIX_CHANNELS: usize = 8;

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
/// `AV_CH_BACK_CENTER` / `SPEAKER_BACK_CENTER`.
pub const CH_BACK_CENTER: u64 = 0x0000_0100;
/// `AV_CH_SIDE_LEFT` / `SPEAKER_SIDE_LEFT`.
pub const CH_SIDE_LEFT: u64 = 0x0000_0200;
/// `AV_CH_SIDE_RIGHT` / `SPEAKER_SIDE_RIGHT`.
pub const CH_SIDE_RIGHT: u64 = 0x0000_0400;

/// `FFmpeg` `AV_CH_LAYOUT_MONO` (`FC`).
pub const MASK_MONO: u64 = CH_FRONT_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_STEREO` (`FL | FR`).
pub const MASK_STEREO: u64 = CH_FRONT_LEFT | CH_FRONT_RIGHT;
/// `FFmpeg` `AV_CH_LAYOUT_2POINT1` (`FL | FR | LFE`).
pub const MASK_2POINT1: u64 = MASK_STEREO | CH_LOW_FREQUENCY;
/// `FFmpeg` `AV_CH_LAYOUT_SURROUND` (`FL | FR | FC`, 3.0).
pub const MASK_3POINT0: u64 = MASK_STEREO | CH_FRONT_CENTER;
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
/// `FFmpeg` `AV_CH_LAYOUT_6POINT1` (`FL | FR | FC | LFE | BC | SL | SR`).
pub const MASK_6POINT1: u64 = MASK_5POINT1_SIDE | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_6POINT1_BACK` (`FL | FR | FC | LFE | BL | BR | BC`).
pub const MASK_6POINT1_BACK: u64 = MASK_5POINT1_BACK | CH_BACK_CENTER;
/// `FFmpeg` `AV_CH_LAYOUT_7POINT1` (`FL | FR | FC | LFE | BL | BR | SL | SR`).
pub const MASK_7POINT1: u64 = MASK_5POINT1_BACK | CH_SIDE_LEFT | CH_SIDE_RIGHT;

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
/// `AudioObjectType_BackCenter`.
pub const SPATIAL_OBJ_BACK_CENTER: u32 = 1 << 16;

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

/// Static channel order for `6.1` spatial bed.
pub const SPATIAL_BED_6POINT1: &[u32] = &[
    SPATIAL_OBJ_FRONT_LEFT,
    SPATIAL_OBJ_FRONT_RIGHT,
    SPATIAL_OBJ_FRONT_CENTER,
    SPATIAL_OBJ_LOW_FREQUENCY,
    SPATIAL_OBJ_BACK_CENTER,
    SPATIAL_OBJ_SIDE_LEFT,
    SPATIAL_OBJ_SIDE_RIGHT,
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
    /// 8 channels: `FL, FR, FC, LFE, BL, BR, SL, SR` (`7.1`).
    Layout7Point1,
    /// Fallback for non-standard or unlabelled channel counts.
    Custom(u16),
}

impl ChannelLayout {
    /// Infers a standard layout from an `FFmpeg` `AVChannelLayout.u.mask` and channel count.
    ///
    /// When `mask == 0` (unspecified) or unrecognized, falls back to [`Self::from_channel_count`].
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
            (MASK_6POINT1 | MASK_6POINT1_BACK, 7) => Self::Layout6Point1,
            (MASK_7POINT1, 8) => Self::Layout7Point1,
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
            Self::Layout6Point1 => 7,
            Self::Layout7Point1 => 8,
            Self::Custom(n) => {
                if n == 0 {
                    1
                } else {
                    n
                }
            }
        }
    }

    /// Corresponding Windows `WAVEFORMATEXTENSIBLE::dwChannelMask` (`SPEAKER_*` bitmask).
    #[must_use]
    pub const fn wasapi_channel_mask(self) -> u32 {
        #[allow(clippy::cast_possible_truncation)]
        match self {
            Self::Mono => MASK_MONO as u32,
            Self::Stereo => MASK_STEREO as u32,
            Self::Layout2Point1 => MASK_2POINT1 as u32,
            Self::Layout3Point0 => MASK_3POINT0 as u32,
            Self::Quad => MASK_QUAD as u32,
            Self::Layout5Point0 => MASK_5POINT0_BACK as u32,
            Self::Layout5Point1 => MASK_5POINT1_BACK as u32,
            Self::Layout5Point1Side => MASK_5POINT1_SIDE as u32,
            Self::Layout6Point1 => MASK_6POINT1 as u32,
            Self::Layout7Point1 => MASK_7POINT1 as u32,
            Self::Custom(_) => 0,
        }
    }

    /// `true` for surround layouts (5.0, 5.1, 5.1(side), 6.1, 7.1) that benefit from Windows
    /// spatial audio or multichannel pass-through.
    #[must_use]
    pub const fn is_surround(self) -> bool {
        matches!(
            self,
            Self::Layout5Point0
                | Self::Layout5Point1
                | Self::Layout5Point1Side
                | Self::Layout6Point1
                | Self::Layout7Point1
        )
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

    let preferred: &[(ChannelLayout, &[u32])] = match src_layout {
        ChannelLayout::Layout5Point0 => &[
            (ChannelLayout::Layout5Point0, SPATIAL_BED_5POINT0),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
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
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
        ],
        ChannelLayout::Layout7Point1 => &[
            (ChannelLayout::Layout7Point1, SPATIAL_BED_7POINT1),
            (ChannelLayout::Layout5Point1Side, SPATIAL_BED_5POINT1_SIDE),
            (ChannelLayout::Layout5Point1, SPATIAL_BED_5POINT1_BACK),
        ],
        _ => &[],
    };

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
/// - Downmix matrices follow `FFmpeg` `libswresample` (`rematrix_maxval = 1.0`) coefficients
///   (`center = -3 dB`, `surround = -3 dB`, `lfe = 0.0`, normalized by `1 / max_row_sum` when
///   `max_row_sum > 1.0`) so loudness and peak levels match Aegisub with zero clipping.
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

/// Normalizes stereo matrix rows by `1 / max_row_sum` when `max_row_sum > 1.0`, matching
/// `FFmpeg` `libswresample` (`rematrix_maxval = 1.0`) clip-free downmix normalization, and
/// returns the normalization factor (`1.0` when `max_row_sum <= 1.0`).
fn stereo_matrix_max_row_sum(
    m: &[[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
    src_ch: usize,
) -> f32 {
    let sum_l: f32 = m[0].iter().take(src_ch).map(|v| v.abs()).sum();
    let sum_r: f32 = m[1].iter().take(src_ch).map(|v| v.abs()).sum();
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
    match src {
        ChannelLayout::Mono => {
            // FC -> L, R
            m[0][0] = 1.0;
            m[1][0] = 1.0;
        }
        ChannelLayout::Stereo => {
            m[0][0] = 1.0;
            m[1][1] = 1.0;
        }
        ChannelLayout::Layout2Point1 => {
            // FL, FR, LFE
            m[0][0] = 1.0;
            m[0][2] = lfe;
            m[1][1] = 1.0;
            m[1][2] = lfe;
        }
        ChannelLayout::Layout3Point0 => {
            // FL, FR, FC
            m[0][0] = 1.0;
            m[0][2] = c;
            m[1][1] = 1.0;
            m[1][2] = c;
        }
        ChannelLayout::Quad => {
            // FL, FR, BL, BR
            m[0][0] = 1.0;
            m[0][2] = s;
            m[1][1] = 1.0;
            m[1][3] = s;
        }
        ChannelLayout::Layout5Point0 => {
            // FL, FR, FC, BL/SL, BR/SR
            m[0][0] = 1.0;
            m[0][2] = c;
            m[0][3] = s;
            m[1][1] = 1.0;
            m[1][2] = c;
            m[1][4] = s;
        }
        ChannelLayout::Layout5Point1 | ChannelLayout::Layout5Point1Side => {
            // FL(0), FR(1), FC(2), LFE(3), SL/BL(4), SR/BR(5)
            m[0][0] = 1.0;
            m[0][2] = c;
            m[0][3] = lfe;
            m[0][4] = s;
            m[1][1] = 1.0;
            m[1][2] = c;
            m[1][3] = lfe;
            m[1][5] = s;
        }
        ChannelLayout::Layout6Point1 => {
            // FL(0), FR(1), FC(2), LFE(3), BC(4), SL(5), SR(6)
            // BC splits power equally (-3 dB = FRAC_1_SQRT_2 of surround gain per side).
            let bc = s * FRAC_1_SQRT_2;
            m[0][0] = 1.0;
            m[0][2] = c;
            m[0][3] = lfe;
            m[0][4] = bc;
            m[0][5] = s;
            m[1][1] = 1.0;
            m[1][2] = c;
            m[1][3] = lfe;
            m[1][4] = bc;
            m[1][6] = s;
        }
        ChannelLayout::Layout7Point1 => {
            // FL(0), FR(1), FC(2), LFE(3), BL(4), BR(5), SL(6), SR(7)
            m[0][0] = 1.0;
            m[0][2] = c;
            m[0][3] = lfe;
            m[0][4] = s;
            m[0][6] = s;
            m[1][1] = 1.0;
            m[1][2] = c;
            m[1][3] = lfe;
            m[1][5] = s;
            m[1][7] = s;
        }
        ChannelLayout::Custom(n) => {
            let n = usize::from(n).min(MAX_MIX_CHANNELS);
            if n == 1 {
                m[0][0] = 1.0;
                m[1][0] = 1.0;
            } else {
                for i in 0..n {
                    m[i % 2][i] = 1.0;
                }
            }
        }
    }
    usize::from(src.channels()).min(MAX_MIX_CHANNELS)
}

/// Returns the `FFmpeg` `libswresample` (`rematrix_maxval = 1.0`) stereo downmix normalization
/// scale (`1 / max_row_sum`) for `src` and `levels` (`1.0` for mono/stereo).
///
/// Applying the same normalization scale to Windows Spatial Audio bed objects ensures Spatial OFF
/// and Spatial ON play at consistent loudness and peak levels instead of summing surround objects
/// above Aegisub's downmix level.
#[must_use]
pub fn stereo_downmix_norm(src: ChannelLayout, levels: DownmixLevels) -> f32 {
    let mut m = [[0.0f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS];
    let src_ch = fill_stereo_unnormalized(src, levels.sanitized(), &mut m);
    let max_sum = stereo_matrix_max_row_sum(&m, src_ch);
    if max_sum > 1.0 + 1e-6 {
        1.0 / max_sum
    } else {
        1.0
    }
}

/// Standard ITU-R BS.775 / `FFmpeg` `libswresample` downmix coefficients into stereo `[L, R]`.
fn build_to_stereo(
    src: ChannelLayout,
    levels: DownmixLevels,
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) {
    let src_ch = fill_stereo_unnormalized(src, levels, m);
    let max_sum = stereo_matrix_max_row_sum(m, src_ch);
    if max_sum > 1.0 + 1e-6 {
        let scale = 1.0 / max_sum;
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
    for i in 0..src_ch {
        row[i] = f32::midpoint(stereo[0][i], stereo[1][i]);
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
    Bc,
    Sl,
    Sr,
}

const fn layout_speakers(layout: ChannelLayout) -> &'static [Speaker] {
    use Speaker::{Bc, Bl, Br, Fc, Fl, Fr, Lfe, Sl, Sr};
    match layout {
        ChannelLayout::Mono => &[Fc],
        ChannelLayout::Stereo => &[Fl, Fr],
        ChannelLayout::Layout2Point1 => &[Fl, Fr, Lfe],
        ChannelLayout::Layout3Point0 => &[Fl, Fr, Fc],
        ChannelLayout::Quad => &[Fl, Fr, Bl, Br],
        ChannelLayout::Layout5Point0 => &[Fl, Fr, Fc, Bl, Br],
        ChannelLayout::Layout5Point1 => &[Fl, Fr, Fc, Lfe, Bl, Br],
        ChannelLayout::Layout5Point1Side => &[Fl, Fr, Fc, Lfe, Sl, Sr],
        ChannelLayout::Layout6Point1 => &[Fl, Fr, Fc, Lfe, Bc, Sl, Sr],
        ChannelLayout::Layout7Point1 => &[Fl, Fr, Fc, Lfe, Bl, Br, Sl, Sr],
        ChannelLayout::Custom(_) => &[],
    }
}

fn find_speaker(speakers: &[Speaker], target: Speaker) -> Option<usize> {
    speakers.iter().position(|&s| s == target)
}

/// Maps `src` onto a multichannel (`>= 3` ch) WASAPI `WAVEFORMATEXTENSIBLE` destination layout.
fn build_to_multichannel(
    src: ChannelLayout,
    dst: ChannelLayout,
    m: &mut [[f32; MAX_MIX_CHANNELS]; MAX_MIX_CHANNELS],
) {
    let src_speakers = layout_speakers(src);
    let dst_speakers = layout_speakers(dst);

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
            if let Some(fl) = find_speaker(dst_speakers, Speaker::Fl) {
                m[fl][0] = 1.0;
            }
            if let Some(fr) = find_speaker(dst_speakers, Speaker::Fr) {
                m[fr][0] = 1.0;
            }
        }
        return;
    }

    let c = FRAC_1_SQRT_2;

    for (si, &spk) in src_speakers.iter().enumerate() {
        // 1. Exact speaker match (zero-loss pass-through).
        if let Some(di) = find_speaker(dst_speakers, spk) {
            m[di][si] = 1.0;
            continue;
        }

        // 2. Semantic surround / center fallbacks when exact speaker slot is absent on the device.
        match spk {
            Speaker::Sl => {
                if let Some(bl) = find_speaker(dst_speakers, Speaker::Bl) {
                    m[bl][si] += 1.0;
                } else if let Some(fl) = find_speaker(dst_speakers, Speaker::Fl) {
                    m[fl][si] += c;
                }
            }
            Speaker::Sr => {
                if let Some(br) = find_speaker(dst_speakers, Speaker::Br) {
                    m[br][si] += 1.0;
                } else if let Some(fr) = find_speaker(dst_speakers, Speaker::Fr) {
                    m[fr][si] += c;
                }
            }
            Speaker::Bl => {
                if let Some(sl) = find_speaker(dst_speakers, Speaker::Sl) {
                    m[sl][si] += 1.0;
                } else if let Some(fl) = find_speaker(dst_speakers, Speaker::Fl) {
                    m[fl][si] += c;
                }
            }
            Speaker::Br => {
                if let Some(sr) = find_speaker(dst_speakers, Speaker::Sr) {
                    m[sr][si] += 1.0;
                } else if let Some(fr) = find_speaker(dst_speakers, Speaker::Fr) {
                    m[fr][si] += c;
                }
            }
            Speaker::Bc => {
                if let (Some(bl), Some(br)) = (
                    find_speaker(dst_speakers, Speaker::Bl),
                    find_speaker(dst_speakers, Speaker::Br),
                ) {
                    m[bl][si] += c;
                    m[br][si] += c;
                } else if let (Some(sl), Some(sr)) = (
                    find_speaker(dst_speakers, Speaker::Sl),
                    find_speaker(dst_speakers, Speaker::Sr),
                ) {
                    m[sl][si] += c;
                    m[sr][si] += c;
                } else {
                    if let Some(fl) = find_speaker(dst_speakers, Speaker::Fl) {
                        m[fl][si] += 0.5;
                    }
                    if let Some(fr) = find_speaker(dst_speakers, Speaker::Fr) {
                        m[fr][si] += 0.5;
                    }
                }
            }
            Speaker::Fc => {
                if let Some(fl) = find_speaker(dst_speakers, Speaker::Fl) {
                    m[fl][si] += c;
                }
                if let Some(fr) = find_speaker(dst_speakers, Speaker::Fr) {
                    m[fr][si] += c;
                }
            }
            Speaker::Lfe | Speaker::Fl | Speaker::Fr => {
                // LFE omitted if destination has no LFE channel (matches `FFmpeg` default).
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_LAYOUTS: [ChannelLayout; 10] = [
        ChannelLayout::Mono,
        ChannelLayout::Stereo,
        ChannelLayout::Layout2Point1,
        ChannelLayout::Layout3Point0,
        ChannelLayout::Quad,
        ChannelLayout::Layout5Point0,
        ChannelLayout::Layout5Point1,
        ChannelLayout::Layout5Point1Side,
        ChannelLayout::Layout6Point1,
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
            ChannelLayout::from_ffmpeg_mask(MASK_7POINT1, 8),
            ChannelLayout::Layout7Point1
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
    fn downmix_to_stereo_matches_swresample_and_never_clips() {
        let c = FRAC_1_SQRT_2;
        let norm_51 = 1.0 / (1.0 + 2.0 * c);
        let c_51 = c * norm_51;

        // 5.1(back) and 5.1(side) -> Stereo: exact FFmpeg libswresample normalized coefficients
        // (FL/FR = 1/(1+sqrt(2)), FC = (1/sqrt(2))/(1+sqrt(2)), SL/SR = (1/sqrt(2))/(1+sqrt(2)), LFE = 0.0).
        for layout in [
            ChannelLayout::Layout5Point1,
            ChannelLayout::Layout5Point1Side,
        ] {
            let mixer = ChannelMixer::new(layout, ChannelLayout::Stereo);
            assert!(!mixer.needs_limiter());
            assert!(mixer.row_abs_sum(0) <= 1.0 + 1e-6);
            assert!(mixer.row_abs_sum(1) <= 1.0 + 1e-6);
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

            // Centre-only dialogue signal plays identically on L & R at swresample normalized level.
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
        let s30 = 1.0 / (1.0 + c);
        let s51 = 1.0 / (1.0 + 2.0 * c);
        let s61 = 1.0 / (1.5 + 2.0 * c);
        let s71 = 1.0 / (1.0 + 3.0 * c);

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

            ChannelLayout::Custom(_) => Vec::new(),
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

        let norm = 1.0f64 / (1.0 + std::f64::consts::SQRT_2);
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
    }
}
