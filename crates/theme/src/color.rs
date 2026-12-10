//! Color-space math (sRGB <-> Linear RGB <-> XYZ <-> CIELAB / `OKLab`), WCAG 2.1 contrast,
//! Bradford chromatic adaptation (D65 -> warm CCT), and Viénot 1999 CVD simulation.

use std::sync::LazyLock;

/// 8-bit sRGB RGBA color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgba8 {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba8 {
    /// Creates an opaque sRGB color.
    #[must_use]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    /// Creates an sRGB color with explicit alpha.
    #[must_use]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Formats as `#RRGGBB` hex string.
    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }
}

/// CIELAB (D65) coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lab {
    pub l: f64,
    pub a: f64,
    pub b: f64,
}

impl Lab {
    /// Chroma `C* = sqrt(a*^2 + b*^2)`.
    #[inline]
    #[must_use]
    pub fn chroma(self) -> f64 {
        self.a.hypot(self.b)
    }
}

/// `OKLab` perceptual coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OkLab {
    pub l: f64,
    pub a: f64,
    pub b: f64,
}

/// Color-vision deficiency simulation model (Viénot et al. 1999 linear sRGB matrices).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CvdKind {
    Deuteranopia,
    Protanopia,
}

fn srgb_f64_to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[allow(clippy::excessive_precision, clippy::unreadable_literal)]
pub(crate) static SRGB_TO_LINEAR: [f64; 256] = [
    0.0,
    0.0003035269835488375,
    0.000607053967097675,
    0.0009105809506465125,
    0.00121410793419535,
    0.0015176349177441874,
    0.001821161901293025,
    0.0021246888848418626,
    0.0024282158683907,
    0.0027317428519395373,
    0.003035269835488375,
    0.003346535763899161,
    0.003676507324047436,
    0.004024717018496307,
    0.004391442037410293,
    0.004776953480693729,
    0.005181516702338386,
    0.005605391624202723,
    0.006048833022857054,
    0.006512090792594475,
    0.006995410187265387,
    0.007499032043226175,
    0.008023192985384994,
    0.008568125618069307,
    0.009134058702220787,
    0.00972121732023785,
    0.010329823029626936,
    0.010960094006488246,
    0.011612245179743885,
    0.012286488356915872,
    0.012983032342173012,
    0.013702083047289686,
    0.014443843596092545,
    0.01520851442291271,
    0.01599629336550963,
    0.016807375752887384,
    0.017641954488384078,
    0.018500220128379697,
    0.019382360956935723,
    0.0202885630566524,
    0.021219010376003555,
    0.02217388479338738,
    0.02315336617811041,
    0.024157632448504756,
    0.02518685962736163,
    0.026241221894849898,
    0.027320891639074894,
    0.028426039504420793,
    0.0295568344378088,
    0.030713443732993635,
    0.03189603307301153,
    0.033104766570885055,
    0.03433980680868217,
    0.03560131487502034,
    0.03688945040110004,
    0.0382043715953465,
    0.03954623527673284,
    0.04091519690685319,
    0.042311410620809675,
    0.043735029256973465,
    0.04518620438567554,
    0.046665086336880095,
    0.04817182422688942,
    0.04970656598412723,
    0.05126945837404324,
    0.052860647023180246,
    0.05448027644244237,
    0.05612849004960009,
    0.05780543019106723,
    0.0595112381629812,
    0.06124605423161761,
    0.06301001765316767,
    0.06480326669290577,
    0.06662593864377289,
    0.06847816984440017,
    0.07036009569659588,
    0.07227185068231748,
    0.07421356838014963,
    0.07618538148130785,
    0.07818742180518633,
    0.08021982031446832,
    0.0822827071298148,
    0.08437621154414882,
    0.08650046203654976,
    0.08865558628577294,
    0.09084171118340768,
    0.09305896284668745,
    0.0953074666309647,
    0.09758734714186246,
    0.09989872824711389,
    0.10224173308810132,
    0.10461648409110419,
    0.10702310297826761,
    0.10946171077829933,
    0.1119324278369056,
    0.11443537382697373,
    0.11697066775851084,
    0.11953842798834562,
    0.12213877222960187,
    0.12477181756095049,
    0.12743768043564743,
    0.1301364766903643,
    0.13286832155381798,
    0.13563332965520566,
    0.13843161503245183,
    0.14126329114027164,
    0.14412847085805777,
    0.14702726649759498,
    0.14995978981060856,
    0.15292615199615017,
    0.1559264637078274,
    0.1589608350608804,
    0.162029375639111,
    0.1651321945016676,
    0.16826940018969075,
    0.1714411007328226,
    0.17464740365558504,
    0.17788841598362912,
    0.18116424424986022,
    0.184474994500441,
    0.18782077230067787,
    0.19120168274079138,
    0.1946178304415758,
    0.19806931955994886,
    0.20155625379439707,
    0.20507873639031693,
    0.20863687014525575,
    0.21223075741405523,
    0.21586050011389926,
    0.2195261997292692,
    0.2232279573168085,
    0.22696587351009836,
    0.23074004852434915,
    0.23455058216100522,
    0.238397573812271,
    0.24228112246555486,
    0.24620132670783548,
    0.25015828472995344,
    0.25415209433082675,
    0.2581828529215958,
    0.26225065752969623,
    0.26635560480286247,
    0.2704977910130658,
    0.27467731206038465,
    0.2788942634768104,
    0.2831487404299921,
    0.2874408377269175,
    0.29177064981753587,
    0.2961382707983211,
    0.3005437944157765,
    0.3049873140698863,
    0.30946892281750854,
    0.31398871337571754,
    0.31854677812509186,
    0.32314320911295075,
    0.3277780980565422,
    0.33245153634617935,
    0.33716361504833037,
    0.3419144249086609,
    0.3467040563550296,
    0.35153259950043936,
    0.3564001441459435,
    0.3613067797835095,
    0.3662525955988395,
    0.3712376804741491,
    0.3762621229909065,
    0.38132601143253014,
    0.386429433787049,
    0.39157247774972326,
    0.39675523072562685,
    0.4019777798321958,
    0.4072402119017367,
    0.41254261348390375,
    0.4178850708481375,
    0.4232676699860717,
    0.4286904966139066,
    0.43415363617474895,
    0.4396571738409188,
    0.44520119451622786,
    0.45078578283822346,
    0.45641102318040466,
    0.4620769996544071,
    0.467783796112159,
    0.47353149614800955,
    0.4793201831008268,
    0.4851499400560704,
    0.4910208498478356,
    0.4969329950608704,
    0.5028864580325687,
    0.5088813208549338,
    0.5149176653765214,
    0.5209955732043543,
    0.5271151257058131,
    0.5332764040105052,
    0.5394794890121072,
    0.5457244613701866,
    0.5520114015120001,
    0.5583403896342679,
    0.5647115057049292,
    0.5711248294648731,
    0.5775804404296506,
    0.5840784178911641,
    0.5906188409193369,
    0.5972017883637634,
    0.6038273388553378,
    0.6104955708078648,
    0.6172065624196511,
    0.6239603916750761,
    0.6307571363461468,
    0.6375968739940326,
    0.6444796819705821,
    0.6514056374198242,
    0.6583748172794485,
    0.665387298282272,
    0.6724431569576875,
    0.6795424696330938,
    0.6866853124353135,
    0.6938717612919899,
    0.7011018919329731,
    0.7083757798916868,
    0.7156935005064807,
    0.7230551289219693,
    0.7304607400903537,
    0.7379104087727308,
    0.7454042095403874,
    0.7529422167760779,
    0.7605245046752924,
    0.768151147247507,
    0.7758222183174236,
    0.7835377915261935,
    0.7912979403326302,
    0.799102738014409,
    0.8069522576692516,
    0.8148465722161012,
    0.8227857543962835,
    0.8307698767746546,
    0.83879901174074,
    0.846873231509858,
    0.8549926081242338,
    0.8631572134541023,
    0.8713671191987972,
    0.8796223968878317,
    0.8879231178819663,
    0.8962693533742664,
    0.9046611743911496,
    0.9130986517934192,
    0.9215818562772946,
    0.9301108583754237,
    0.938685728457888,
    0.9473065367331999,
    0.9559733532492861,
    0.9646862478944651,
    0.9734452903984125,
    0.9822505503331171,
    0.9911020971138298,
    1.0,
];

pub(crate) struct SrgbLuts {
    pub(crate) to_linear: [f64; 256],
    /// Midpoint linear thresholds: `v < thresholds[i]` maps to `<= i`.
    thresholds: [f64; 256],
    /// Coarse lower-bound table indexed by `(c * 1023.0) as usize`.
    coarse: [u8; 1024],
}

static SRGB_LUTS: LazyLock<SrgbLuts> = LazyLock::new(|| {
    let mut thresholds = [0.0f64; 256];
    for (i, slot) in thresholds.iter_mut().enumerate() {
        *slot = if i < 255 {
            srgb_f64_to_linear((i as f64 + 0.5) / 255.0)
        } else {
            2.0
        };
    }

    let mut coarse = [0u8; 1024];
    let mut idx = 0usize;
    for (k, slot) in coarse.iter_mut().enumerate() {
        let v = k as f64 / 1023.0;
        while idx < 255 && v >= thresholds[idx] {
            idx += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            *slot = idx as u8;
        }
    }
    SrgbLuts {
        to_linear: SRGB_TO_LINEAR,
        thresholds,
        coarse,
    }
});

impl SrgbLuts {
    #[inline]
    pub(crate) fn u8_to_linear(&self, c: u8) -> f64 {
        self.to_linear[usize::from(c)]
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub(crate) fn linear_to_u8(&self, v: f64) -> u8 {
        if v <= 0.0 || v.is_nan() {
            return 0;
        }
        if v >= 1.0 {
            return 255;
        }
        let bucket = (v * 1023.0) as usize;
        let mut idx = usize::from(self.coarse[bucket.min(1023)]);
        while idx < 255 && v >= self.thresholds[idx] {
            idx += 1;
        }
        idx as u8
    }
}

#[inline]
#[must_use]
pub fn srgb_u8_to_linear(c: u8) -> f64 {
    SRGB_TO_LINEAR[usize::from(c)]
}

#[inline]
pub(crate) fn srgb_luts() -> &'static SrgbLuts {
    &SRGB_LUTS
}

#[inline]
pub(crate) fn cap_chroma_with_lut(color: Rgba8, max_chroma: f64, luts: &SrgbLuts) -> Rgba8 {
    if !max_chroma.is_finite() {
        return color;
    }
    cap_chroma_with_lab(color, max_chroma, luts).0
}

#[inline]
#[must_use]
pub fn linear_to_srgb_u8(v: f64) -> u8 {
    SRGB_LUTS.linear_to_u8(v)
}

#[inline]
pub(crate) fn relative_luminance_with_lut(c: Rgba8, luts: &SrgbLuts) -> f64 {
    0.2126 * luts.u8_to_linear(c.r)
        + 0.7152 * luts.u8_to_linear(c.g)
        + 0.0722 * luts.u8_to_linear(c.b)
}

/// Relative luminance per WCAG 2.1 (`0.0..=1.0`).
#[inline]
#[must_use]
pub fn relative_luminance(c: Rgba8) -> f64 {
    relative_luminance_with_lut(c, &SRGB_LUTS)
}

#[inline]
pub(crate) fn contrast_from_luminance(la: f64, lb: f64) -> f64 {
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// WCAG 2.1 contrast ratio (`1.0..=21.0`).
#[inline]
#[must_use]
pub fn contrast(a: Rgba8, b: Rgba8) -> f64 {
    let luts = &*SRGB_LUTS;
    contrast_from_luminance(
        relative_luminance_with_lut(a, luts),
        relative_luminance_with_lut(b, luts),
    )
}

const RGB_TO_XYZ: [[f64; 3]; 3] = [
    [0.412_456_4, 0.357_576_1, 0.180_437_5],
    [0.212_672_9, 0.715_152_2, 0.072_175_0],
    [0.019_333_9, 0.119_192_0, 0.950_304_1],
];

const XYZ_TO_RGB: [[f64; 3]; 3] = [
    [3.240_454_2, -1.537_138_5, -0.498_531_4],
    [-0.969_266_0, 1.876_010_8, 0.041_556_0],
    [0.055_643_4, -0.204_025_9, 1.057_225_2],
];

const D65_XYZ: [f64; 3] = [0.950_47, 1.000_00, 1.088_83];

// RGB_TO_XYZ with each row pre-divided by `D65_XYZ` so `rgba_to_lab_with_lut` avoids two
// runtime f64 divisions per Lab conversion.
const RGB_TO_XYZ_DIV_D65: [[f64; 3]; 3] = [
    [
        0.412_456_4 / 0.950_47,
        0.357_576_1 / 0.950_47,
        0.180_437_5 / 0.950_47,
    ],
    [0.212_672_9, 0.715_152_2, 0.072_175_0],
    [
        0.019_333_9 / 1.088_83,
        0.119_192_0 / 1.088_83,
        0.950_304_1 / 1.088_83,
    ],
];

// XYZ_TO_RGB with columns pre-multiplied by `D65_XYZ` so `lab_to_rgba_with_lut` avoids three
// runtime multiplications per Lab conversion.
const XYZ_TO_RGB_MUL_D65: [[f64; 3]; 3] = [
    [
        3.240_454_2 * 0.950_47,
        -1.537_138_5,
        -0.498_531_4 * 1.088_83,
    ],
    [-0.969_266_0 * 0.950_47, 1.876_010_8, 0.041_556_0 * 1.088_83],
    [0.055_643_4 * 0.950_47, -0.204_025_9, 1.057_225_2 * 1.088_83],
];

const LAB_EPSILON: f64 = 216.0 / 24_389.0;
const LAB_KAPPA: f64 = 24_389.0 / 27.0;
const LAB_KAPPA_DIV_116: f64 = 841.0 / 108.0;

#[inline]
fn lum_to_lab_l(lum: f64) -> f64 {
    if lum > LAB_EPSILON {
        116.0 * lum.cbrt() - 16.0
    } else {
        LAB_KAPPA * lum
    }
}

#[inline]
pub(crate) fn rgba_to_lab_with_lut(c: Rgba8, luts: &SrgbLuts) -> Lab {
    let xyz_norm = mul_mat3(
        &RGB_TO_XYZ_DIV_D65,
        [
            luts.u8_to_linear(c.r),
            luts.u8_to_linear(c.g),
            luts.u8_to_linear(c.b),
        ],
    );
    let f = |t: f64| {
        if t > LAB_EPSILON {
            t.cbrt()
        } else {
            LAB_KAPPA_DIV_116 * t + 16.0 / 116.0
        }
    };
    let fx = f(xyz_norm[0]);
    let fy = f(xyz_norm[1]);
    let fz = f(xyz_norm[2]);
    Lab {
        l: 116.0 * fy - 16.0,
        a: 500.0 * (fx - fy),
        b: 200.0 * (fy - fz),
    }
}

/// Converts sRGB [`Rgba8`] to CIELAB (D65).
#[must_use]
pub fn rgba_to_lab(c: Rgba8) -> Lab {
    rgba_to_lab_with_lut(c, &SRGB_LUTS)
}

#[inline]
pub(crate) fn lab_to_rgba_with_lut(lab: Lab, alpha: u8, luts: &SrgbLuts) -> Rgba8 {
    let fy = (lab.l + 16.0) / 116.0;
    let fx = lab.a * 0.002 + fy;
    let fz = fy - lab.b * 0.005;
    let inv = |t: f64| {
        let t3 = t * t * t;
        if t3 > LAB_EPSILON {
            t3
        } else {
            (t - 16.0 / 116.0) / LAB_KAPPA_DIV_116
        }
    };
    let rgb = mul_mat3(&XYZ_TO_RGB_MUL_D65, [inv(fx), inv(fy), inv(fz)]);
    Rgba8::rgba(
        luts.linear_to_u8(rgb[0]),
        luts.linear_to_u8(rgb[1]),
        luts.linear_to_u8(rgb[2]),
        alpha,
    )
}

/// Converts CIELAB (D65) to sRGB [`Rgba8`] with alpha `alpha`.
#[must_use]
pub fn lab_to_rgba(lab: Lab, alpha: u8) -> Rgba8 {
    lab_to_rgba_with_lut(lab, alpha, &SRGB_LUTS)
}

/// CIE76 `ΔE` distance in CIELAB.
#[inline]
#[must_use]
pub fn delta_e_lab(a: Rgba8, b: Rgba8) -> f64 {
    let luts = &*SRGB_LUTS;
    let la = rgba_to_lab_with_lut(a, luts);
    let lb = rgba_to_lab_with_lut(b, luts);
    let dl = la.l - lb.l;
    let da = la.a - lb.a;
    let db = la.b - lb.b;
    (dl * dl + da * da + db * db).sqrt()
}

/// Converts sRGB [`Rgba8`] to `OKLab` (Björn Ottosson 2020).
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn rgba_to_oklab(c: Rgba8) -> OkLab {
    let luts = &*SRGB_LUTS;
    let r = luts.u8_to_linear(c.r);
    let g = luts.u8_to_linear(c.g);
    let b = luts.u8_to_linear(c.b);
    let l = (0.412_221_470_8 * r + 0.536_332_536_3 * g + 0.051_445_992_9 * b).cbrt();
    let m = (0.211_903_498_2 * r + 0.680_699_545_1 * g + 0.107_396_956_6 * b).cbrt();
    let s = (0.088_302_461_9 * r + 0.281_718_837_6 * g + 0.629_978_700_5 * b).cbrt();
    OkLab {
        l: 0.210_454_255_3 * l + 0.793_617_785_0 * m - 0.004_072_046_8 * s,
        a: 1.977_998_495_1 * l - 2.428_592_205_0 * m + 0.450_593_709_9 * s,
        b: 0.025_904_037_1 * l + 0.782_771_766_2 * m - 0.808_675_766_0 * s,
    }
}

/// Converts `OKLab` to sRGB [`Rgba8`] with alpha `alpha`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn oklab_to_rgba(ok: OkLab, alpha: u8) -> Rgba8 {
    let luts = &*SRGB_LUTS;
    let l_ = ok.l + 0.396_337_777_4 * ok.a + 0.215_803_757_3 * ok.b;
    let m_ = ok.l - 0.105_561_345_8 * ok.a - 0.063_854_172_8 * ok.b;
    let s_ = ok.l - 0.089_484_177_5 * ok.a - 1.291_485_548_0 * ok.b;
    let l = l_ * l_ * l_;
    let m = m_ * m_ * m_;
    let s = s_ * s_ * s_;
    let r = 4.076_741_662_1 * l - 3.307_711_591_3 * m + 0.230_969_929_2 * s;
    let g = -1.268_438_004_6 * l + 2.609_757_401_1 * m - 0.341_319_396_5 * s;
    let b = -0.004_196_086_3 * l - 0.703_418_614_7 * m + 1.707_614_701_0 * s;
    Rgba8::rgba(
        luts.linear_to_u8(r),
        luts.linear_to_u8(g),
        luts.linear_to_u8(b),
        alpha,
    )
}

/// Simulates deuteranopia or protanopia using Viénot 1999 linear-sRGB matrices.
#[must_use]
pub fn simulate_cvd(c: Rgba8, kind: CvdKind) -> Rgba8 {
    let luts = &*SRGB_LUTS;
    let r = luts.u8_to_linear(c.r);
    let g = luts.u8_to_linear(c.g);
    let b = luts.u8_to_linear(c.b);
    let (nr, ng, nb) = match kind {
        CvdKind::Deuteranopia => (
            0.292_75 * r + 0.707_25 * g,
            0.292_75 * r + 0.707_25 * g,
            -0.022_34 * r + 0.022_34 * g + b,
        ),
        CvdKind::Protanopia => (
            0.112_38 * r + 0.887_62 * g,
            0.112_38 * r + 0.887_62 * g,
            0.004_01 * r - 0.004_01 * g + b,
        ),
    };
    Rgba8::rgba(
        luts.linear_to_u8(nr),
        luts.linear_to_u8(ng),
        luts.linear_to_u8(nb),
        c.a,
    )
}

/// Maps Eye Comfort `strength` (`0..=100`) to its target correlated color temperature in Kelvin
/// (`0 -> 6504 K`, `60 -> 4500 K`, `100 -> 3400 K`).
#[inline]
#[must_use]
pub fn cct_kelvin_for_strength(strength: u8) -> f64 {
    let s = f64::from(strength.min(100)) / 100.0;
    if s <= 0.6 {
        6504.0 - (6504.0 - 4500.0) * (s / 0.6)
    } else {
        4500.0 - (4500.0 - 3400.0) * ((s - 0.6) / 0.4)
    }
}

/// Computes CIE XYZ white point for a Planckian blackbody at temperature `kelvin` (`2000..=10000 K`).
fn cct_to_xyz(kelvin: f64) -> [f64; 3] {
    let t = kelvin.clamp(2000.0, 10_000.0);
    let inv_t = 1.0 / t;
    let inv_t2 = inv_t * inv_t;
    let inv_t3 = inv_t2 * inv_t;
    // Kang et al. (2002) Planckian locus approximation
    let x = if t <= 4000.0 {
        -0.266_123_9e9 * inv_t3 - 0.234_358_9e6 * inv_t2 + 0.877_695_6e3 * inv_t + 0.179_910
    } else {
        -3.025_846_9e9 * inv_t3 + 2.107_037_9e6 * inv_t2 + 0.222_634_7e3 * inv_t + 0.240_390
    };
    let x2 = x * x;
    let x3 = x2 * x;
    let y = if t <= 2222.0 {
        -1.106_381_4 * x3 - 1.348_110_20 * x2 + 2.185_558_32 * x - 0.202_196_83
    } else if t <= 4000.0 {
        -0.954_947_6 * x3 - 1.374_185_93 * x2 + 2.091_370_15 * x - 0.167_488_67
    } else {
        3.081_758_0 * x3 - 5.873_386_70 * x2 + 3.751_129_97 * x - 0.370_014_83
    };
    let inv_y = 1.0 / y;
    [x * inv_y, 1.0, (1.0 - x - y) * inv_y]
}

/// Bradford cone-response matrix (`M_BFD`) and its inverse.
const BFD_M: [[f64; 3]; 3] = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];
const BFD_INV: [[f64; 3]; 3] = [
    [0.986_992_9, -0.147_054_3, 0.159_962_7],
    [0.432_305_3, 0.518_360_3, 0.049_291_2],
    [-0.008_528_7, 0.040_042_8, 0.968_486_7],
];

#[inline]
fn mul_mat3(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

#[inline]
fn mat3_mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for r in 0..3 {
        for c in 0..3 {
            out[r][c] = a[r][0] * b[0][c] + a[r][1] * b[1][c] + a[r][2] * b[2][c];
        }
    }
    out
}

/// Precomputed linear-RGB Bradford chromatic-adaptation matrix for a given Eye Comfort strength.
/// Computing this once and reusing it across a full palette avoids redundant matrix builds.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WarmTransform {
    mat: [[f64; 3]; 3],
    blue_scale: f64,
    identity: bool,
}

impl WarmTransform {
    pub(crate) fn new(strength: u8) -> Self {
        let clamped = strength.min(100);
        if clamped == 0 {
            return Self {
                mat: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                blue_scale: 1.0,
                identity: true,
            };
        }
        let s = f64::from(clamped) / 100.0;
        let cct = cct_kelvin_for_strength(clamped);
        let dst_white = cct_to_xyz(cct);
        let src_lms = mul_mat3(&BFD_M, D65_XYZ);
        let dst_lms = mul_mat3(&BFD_M, dst_white);
        let scale = [
            dst_lms[0] / src_lms[0],
            dst_lms[1] / src_lms[1],
            dst_lms[2] / src_lms[2],
        ];
        // Compose: XYZ_TO_RGB * BFD_INV * diag(scale) * BFD_M * RGB_TO_XYZ
        let scaled_bfd = [
            [
                scale[0] * BFD_M[0][0],
                scale[0] * BFD_M[0][1],
                scale[0] * BFD_M[0][2],
            ],
            [
                scale[1] * BFD_M[1][0],
                scale[1] * BFD_M[1][1],
                scale[1] * BFD_M[1][2],
            ],
            [
                scale[2] * BFD_M[2][0],
                scale[2] * BFD_M[2][1],
                scale[2] * BFD_M[2][2],
            ],
        ];
        let xyz_adapt = mat3_mul(&BFD_INV, &scaled_bfd);
        let mat = mat3_mul(&XYZ_TO_RGB, &mat3_mul(&xyz_adapt, &RGB_TO_XYZ));
        Self {
            mat,
            blue_scale: 1.0 - 0.25 * s * s,
            identity: false,
        }
    }

    #[inline]
    pub(crate) fn apply(&self, color: Rgba8) -> Rgba8 {
        self.apply_with_lut(color, &SRGB_LUTS)
    }

    #[inline]
    pub(crate) fn apply_with_lut(&self, color: Rgba8, luts: &SrgbLuts) -> Rgba8 {
        if self.identity {
            return color;
        }
        let mut rgb = mul_mat3(
            &self.mat,
            [
                luts.u8_to_linear(color.r),
                luts.u8_to_linear(color.g),
                luts.u8_to_linear(color.b),
            ],
        );
        // Subtle gamut-preserving normalization + small luminance-range compression
        let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
        if max_c > 1.0 {
            let inv = 1.0 / max_c;
            rgb[0] *= inv;
            rgb[1] *= inv;
            rgb[2] *= inv;
        }
        // Extra linear-blue attenuation ramping smoothly up to 25% at strength 100
        rgb[2] *= self.blue_scale;

        Rgba8::rgba(
            luts.linear_to_u8(rgb[0]),
            luts.linear_to_u8(rgb[1]),
            luts.linear_to_u8(rgb[2]),
            color.a,
        )
    }
}

/// Applies Bradford chromatic adaptation in linear light from D65 (`6504 K`) to a warm white point
/// determined by `strength` (`0..=100`: `0 -> 6504 K`, `60 -> 4500 K`, `100 -> 3400 K`), plus
/// gentle linear-blue attenuation at high strengths to guarantee `<= 50%` linear blue at `100`.
#[must_use]
pub fn warm(color: Rgba8, strength: u8) -> Rgba8 {
    WarmTransform::new(strength).apply(color)
}

#[inline]
pub(crate) fn cap_chroma_with_lab(color: Rgba8, max_chroma: f64, luts: &SrgbLuts) -> (Rgba8, Lab) {
    let mut lab = rgba_to_lab_with_lut(color, luts);
    let cap = max_chroma.max(0.0);
    let c = lab.chroma();
    if c > cap && c > 1e-6 {
        let scale = cap / c;
        lab.a *= scale;
        lab.b *= scale;
        return (lab_to_rgba_with_lut(lab, color.a, luts), lab);
    }
    (color, lab)
}

/// Caps CIELAB chroma `C*` of `color` to `max_chroma` while preserving `L*` and hue.
#[must_use]
pub fn cap_chroma(color: Rgba8, max_chroma: f64) -> Rgba8 {
    if !max_chroma.is_finite() {
        return color;
    }
    cap_chroma_with_lab(color, max_chroma, &SRGB_LUTS).0
}

#[inline]
pub(crate) fn nudge_contrast_with_bg_lum(
    fg: Rgba8,
    bg_lum: f64,
    min_ratio: f64,
    max_ratio: f64,
    luts: &SrgbLuts,
) -> Rgba8 {
    let (min_r, max_r) = if min_ratio <= max_ratio {
        (min_ratio, max_ratio)
    } else {
        (max_ratio, min_ratio)
    };
    let cur = contrast_from_luminance(relative_luminance_with_lut(fg, luts), bg_lum);
    if cur >= min_r && cur <= max_r {
        return fg;
    }
    nudge_contrast_slow(fg, bg_lum, cur, min_r, max_r, luts)
}

#[cold]
#[inline(never)]
fn nudge_contrast_slow(
    fg: Rgba8,
    bg_lum: f64,
    cur: f64,
    min_r: f64,
    max_r: f64,
    luts: &SrgbLuts,
) -> Rgba8 {
    let bg_l = lum_to_lab_l(bg_lum);
    let fg_lab = rgba_to_lab_with_lut(fg, luts);

    // When increasing contrast, search the side of `bg` with the larger luminance headroom
    // (`bg_l >= 50` -> darker fg, `bg_l < 50` -> lighter fg). When decreasing contrast,
    // keep the foreground's existing polarity relative to `bg`.
    let darker_fg = if cur < min_r {
        bg_l >= 50.0
    } else {
        fg_lab.l < bg_l
    };

    // Binary search L* toward the target contrast band, starting from the closed-form luminance
    // estimate so well-behaved inputs converge in 1 step instead of ~10.
    let (mut lo, mut hi) = if darker_fg {
        (4.0_f64, bg_l.min(96.0))
    } else {
        (bg_l.max(4.0), 96.0_f64)
    };

    let mid_band = f64::midpoint(min_r, max_r);
    let target = if cur < min_r {
        (min_r + 0.35).min(mid_band)
    } else {
        (max_r - 0.35).max(mid_band)
    };

    let target_lum = if darker_fg {
        ((bg_lum + 0.05) / target - 0.05).clamp(0.0, 1.0)
    } else {
        (target * (bg_lum + 0.05) - 0.05).clamp(0.0, 1.0)
    };
    let l_guess = lum_to_lab_l(target_lum).clamp(lo, hi);

    let mut best = fg;
    let mut best_err = f64::INFINITY;
    let tol = if max_r - min_r >= 0.7 { 0.12 } else { 0.02 };

    let mut step = |l: f64, lo: &mut f64, hi: &mut f64| -> bool {
        let cand = lab_to_rgba_with_lut(
            Lab {
                l,
                a: fg_lab.a,
                b: fg_lab.b,
            },
            fg.a,
            luts,
        );
        let r = contrast_from_luminance(relative_luminance_with_lut(cand, luts), bg_lum);
        let err = (r - target).abs();
        if err < best_err {
            best_err = err;
            best = cand;
            if r >= min_r && r <= max_r && err < tol {
                return true;
            }
        }
        if darker_fg {
            // Lower L* => higher contrast
            if r < target {
                *hi = l;
            } else {
                *lo = l;
            }
        } else {
            // Higher L* => higher contrast
            if r < target {
                *lo = l;
            } else {
                *hi = l;
            }
        }
        false
    };

    if step(l_guess, &mut lo, &mut hi) {
        return best;
    }

    for _ in 0..14 {
        let mid = f64::midpoint(lo, hi);
        if step(mid, &mut lo, &mut hi) || hi - lo < 0.05 {
            break;
        }
    }
    best
}

/// Nudges `fg`'s CIELAB `L*` (preserving hue/chroma) so `contrast(fg, bg)` lands inside
/// `[min_ratio, max_ratio]`.
#[must_use]
pub fn nudge_contrast(fg: Rgba8, bg: Rgba8, min_ratio: f64, max_ratio: f64) -> Rgba8 {
    let luts = &*SRGB_LUTS;
    let bg_lum = relative_luminance_with_lut(bg, luts);
    nudge_contrast_with_bg_lum(fg, bg_lum, min_ratio, max_ratio, luts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_srgb_to_linear_lut_matches_formula_for_all_256_entries() {
        for i in 0..=255u8 {
            let expected = srgb_f64_to_linear(f64::from(i) / 255.0);
            let from_static = SRGB_TO_LINEAR[usize::from(i)];
            let from_fn = srgb_u8_to_linear(i);
            let from_luts = srgb_luts().to_linear[usize::from(i)];
            assert!((from_static - expected).abs() < 1e-15, "index {i}");
            assert_eq!(from_fn.to_bits(), from_static.to_bits());
            assert_eq!(from_luts.to_bits(), from_static.to_bits());
        }
    }
}
