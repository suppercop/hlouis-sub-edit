//! Pure-Rust color configuration and HDR / Dolby Vision / gamut transfer math.

/// Output color pipeline mode for GPU and CPU video presentation.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum HdrOutputMode {
    /// Keep transfer-encoded 8-bit sRGB/BT.709/BT.601 output (legacy default).
    #[default]
    EncodedPassthrough,
    /// Tone-map HDR10 (PQ ST.2084), HLG, or Dolby Vision Profile 5 (`IPTPQc2`) to SDR sRGB.
    ToneMapSdr,
    /// Output extended linear scRGB in `Rgba16Float` (`1.0` = 80 nits; negative values preserved).
    ScRgbHdr {
        /// Reference SDR white level in nits (ITU-R BT.2408 recommends `203.0`).
        sdr_white_nits: f32,
        /// Target HDR display peak luminance in nits (used for soft highlight roll-off).
        max_luminance_nits: f32,
    },
}

/// Source color matrix space (mirrors `FFmpeg` `AVColorSpace` values of interest).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorSpaceMatrix {
    #[default]
    Unspecified,
    Bt709,
    Bt601,
    Fcc,
    Smpte240M,
    Bt2020Ncl,
    Bt2020Cl,
    /// Dolby Vision Profile 5 `IPTPQc2` (`AVCOL_SPC_IPT_C2 = 15`).
    DoViProfile5IptPqC2,
}

impl ColorSpaceMatrix {
    /// Maps an `FFmpeg` `AVColorSpace` enum integer to [`ColorSpaceMatrix`].
    #[must_use]
    pub const fn from_av_colorspace(colorspace: i32) -> Self {
        match colorspace {
            1 => Self::Bt709,
            4 => Self::Fcc,
            5 | 6 => Self::Bt601,
            7 => Self::Smpte240M,
            9 => Self::Bt2020Ncl,
            10 => Self::Bt2020Cl,
            15 => Self::DoViProfile5IptPqC2,
            _ => Self::Unspecified,
        }
    }

    /// Integer encoding shared with the GPU uniform buffer.
    #[must_use]
    pub const fn to_u32(self) -> u32 {
        match self {
            Self::Unspecified => 0,
            Self::Bt709 => 1,
            Self::Fcc => 4,
            Self::Bt601 => 6,
            Self::Smpte240M => 7,
            Self::Bt2020Ncl => 9,
            Self::Bt2020Cl => 10,
            Self::DoViProfile5IptPqC2 => 15,
        }
    }
}

/// Field-order control for motion-adaptive `BWDIF + 7-Angle ESTDIF` deinterlacing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeinterlaceField {
    /// Progressive frame; deinterlacing bypassed with zero extra allocations.
    #[default]
    Off,
    /// Keep even scanlines (`y % 2 == 0`) and reconstruct odd scanlines (`y % 2 == 1`).
    TopFieldFirst,
    /// Keep odd scanlines (`y % 2 == 1`) and reconstruct even scanlines (`y % 2 == 0`).
    BottomFieldFirst,
}

/// Per-frame video color, HDR tone-mapping, and deinterlacing configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoColorConfig {
    pub coefficients: [i32; 4],
    pub full_range: bool,
    pub primaries: i32,
    pub transfer: i32,
    pub matrix: ColorSpaceMatrix,
    pub hdr_output: HdrOutputMode,
    pub deinterlace: DeinterlaceField,
    pub max_cll: u32,
    pub max_fall: u32,
    pub mastering_max_nits: f32,
    pub dither: bool,
}

impl Default for VideoColorConfig {
    fn default() -> Self {
        Self {
            coefficients: [0; 4],
            full_range: false,
            primaries: 2,
            transfer: 2,
            matrix: ColorSpaceMatrix::Unspecified,
            hdr_output: HdrOutputMode::EncodedPassthrough,
            deinterlace: DeinterlaceField::Off,
            max_cll: 0,
            max_fall: 0,
            mastering_max_nits: 0.0,
            dither: true,
        }
    }
}

impl VideoColorConfig {
    #[must_use]
    pub const fn with_hdr_output(mut self, hdr_output: HdrOutputMode) -> Self {
        self.hdr_output = hdr_output;
        self
    }

    #[must_use]
    pub const fn with_matrix(mut self, matrix: ColorSpaceMatrix) -> Self {
        self.matrix = matrix;
        self
    }

    #[must_use]
    pub const fn with_deinterlace(mut self, deinterlace: DeinterlaceField) -> Self {
        self.deinterlace = deinterlace;
        self
    }

    #[must_use]
    pub const fn with_hdr_metadata(
        mut self,
        max_cll: u32,
        max_fall: u32,
        mastering_max_nits: f32,
    ) -> Self {
        self.max_cll = max_cll;
        self.max_fall = max_fall;
        self.mastering_max_nits = mastering_max_nits;
        self
    }

    #[must_use]
    pub const fn with_dither(mut self, dither: bool) -> Self {
        self.dither = dither;
        self
    }
}

/// ITU-R BT.2408 diffuse SDR reference white in nits.
pub const BT2408_SDR_WHITE_NITS: f32 = 203.0;

/// SMPTE ST.2084 PQ EOTF: signal `[0, 1]` -> linear display luminance in nits `[0, 10000]`.
#[must_use]
pub fn pq_eotf_nits(n: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.687_5;
    let clamped = n.clamp(0.0, 1.0);
    if clamped <= 0.0 {
        return 0.0;
    }
    let p = clamped.powf(1.0 / M2);
    let num = (p - C1).max(0.0);
    let den = (C2 - C3 * p).max(1e-6);
    (num / den).powf(1.0 / M1) * 10_000.0
}

/// SMPTE ST.2084 PQ OETF: linear nits `[0, 10000]` -> signal `[0, 1]`.
#[must_use]
pub fn pq_oetf_from_nits(nits: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.687_5;
    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

/// ARIB STD-B67 / ITU-R BT.2100 HLG inverse OETF: `[0, 1]` -> scene light `[0, 1]`.
#[must_use]
pub fn hlg_inv_oetf(e: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_7;
    let v = e.clamp(0.0, 1.0);
    if v <= 0.5 {
        (v * v) / 3.0
    } else {
        (((v - C) / A).exp() + B) / 12.0
    }
}

/// ITU-R BT.2390 Hermite EETF in PQ domain, returning mapped target nits.
#[must_use]
pub fn bt2390_map_nits(nits: f32, max_src_nits: f32, target_white_nits: f32) -> f32 {
    let peak = max_src_nits.max(target_white_nits);
    if peak <= target_white_nits + 1.0 {
        return nits.clamp(0.0, target_white_nits);
    }
    let max_lum = pq_oetf_from_nits(peak).max(1e-6);
    let max_tgt = pq_oetf_from_nits(target_white_nits);
    let e1 = (pq_oetf_from_nits(nits) / max_lum).clamp(0.0, 1.0);
    let max_t = (max_tgt / max_lum).clamp(0.0, 1.0);
    let ks = (1.5 * max_t - 0.5).max(0.0);
    let e2 = if e1 >= ks && (1.0 - ks) > 1e-6 {
        let t = ((e1 - ks) / (1.0 - ks)).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        (2.0 * t3 - 3.0 * t2 + 1.0) * ks
            + (t3 - 2.0 * t2 + t) * (1.0 - ks)
            + (-2.0 * t3 + 3.0 * t2) * max_t
    } else {
        e1
    };
    pq_eotf_nits(e2 * max_lum)
}

/// Converts Dolby Vision Profile 5 `[I, P, T]` (`I in [0,1]`, `P,T in [-0.5, 0.5]`)
/// directly to BT.2020 linear RGB in nits `[0, 10000]`.
#[must_use]
pub fn dovi_iptpqc2_to_bt2020_nits(ipt: [f32; 3]) -> [f32; 3] {
    let [i_val, p_val, t_val] = ipt;
    let lp = (i_val + 0.097_569 * p_val + 0.205_226 * t_val).clamp(0.0, 1.0);
    let mp = (i_val - 0.113_876 * p_val + 0.133_217 * t_val).clamp(0.0, 1.0);
    let sp = (i_val + 0.032_615 * p_val - 0.676_887 * t_val).clamp(0.0, 1.0);
    let l_nits = pq_eotf_nits(lp);
    let m_nits = pq_eotf_nits(mp);
    let s_nits = pq_eotf_nits(sp);
    [
        3.436_607 * l_nits - 2.506_452 * m_nits + 0.069_845_4 * s_nits,
        -0.791_329_6 * l_nits + 1.983_600_5 * m_nits - 0.192_270_9 * s_nits,
        -0.025_949_9 * l_nits - 0.098_913_7 * m_nits + 1.124_863_6 * s_nits,
    ]
}

/// Converts linear BT.2020 RGB to linear BT.709 / sRGB RGB (can contain negative values).
#[must_use]
pub fn bt2020_to_bt709(rgb: [f32; 3]) -> [f32; 3] {
    let [r, g, b] = rgb;
    [
        1.660_491 * r - 0.587_641_1 * g - 0.072_849_9 * b,
        -0.124_550_5 * r + 1.132_899_9 * g - 0.008_349_4 * b,
        -0.018_150_8 * r - 0.100_578_9 * g + 1.118_729_7 * b,
    ]
}

/// IEC 61966-2-1 sRGB OETF (`linear -> encoded [0, 1]`).
#[must_use]
pub fn linear_to_srgb(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// IEC 61966-2-1 sRGB EOTF (`encoded -> linear [0, 1]`).
#[must_use]
pub fn srgb_to_linear(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.040_45 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_eotf_roundtrips_and_hits_bt2408_diffuse_white() {
        let pq_203 = pq_oetf_from_nits(BT2408_SDR_WHITE_NITS);
        let recovered = pq_eotf_nits(pq_203);
        assert!(
            (recovered - 203.0).abs() < 0.05,
            "expected ~203 nits, got {recovered}"
        );
        // 75% HLG scene white reaches ~203 nits under nominal 1000-nit OOTF
        let e = hlg_inv_oetf(0.75);
        let nits_hlg = 1000.0 * e.powf(1.2);
        assert!(
            (nits_hlg - 203.0).abs() < 1.0,
            "expected ~203 nits for 75% HLG, got {nits_hlg}"
        );
    }

    #[test]
    fn dovi_profile5_neutral_gray_stays_d65_and_matches_pq() {
        let i = pq_oetf_from_nits(203.0);
        let [r, g, b] = dovi_iptpqc2_to_bt2020_nits([i, 0.0, 0.0]);
        assert!((r - 203.0).abs() < 0.1, "R={r}");
        assert!((g - 203.0).abs() < 0.1, "G={g}");
        assert!((b - 203.0).abs() < 0.1, "B={b}");
    }

    #[test]
    fn bt2020_green_preserves_negative_scrgb_values() {
        let [r, g, b] = bt2020_to_bt709([0.0, 1.0, 0.0]);
        assert!(
            r < -0.5,
            "expected negative R in BT.709 for pure BT.2020 green, got {r}"
        );
        assert!(g > 1.0, "expected >1 G, got {g}");
        assert!(b < 0.0, "expected negative B, got {b}");
    }
}
