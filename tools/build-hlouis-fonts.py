r"""Reproducible generator for HLouis Sans & HLouis Mono custom UI/subtitle-editor fonts.

License: SIL Open Font License 1.1 (OFL-1.1).
Derived from:
  - Inter Variable Font (Copyright 2020 The Inter Project Authors, SIL OFL 1.1, no RFN)
  - JetBrains Mono Regular (Copyright 2020 The JetBrains Mono Project Authors, SIL OFL 1.1, no RFN)

Tailoring applied for HLouisSub (egui / ab_glyph renderer):
  1. HLouis Sans (`HLouisSans-Regular.ttf` for Dark themes & `HLouisSans-Light.ttf` for Light themes):
     - Instantiated from Inter at optical size opsz=14:
         * `HLouisSans-Regular.ttf`: wght=430 (crisp 10.5-14pt legibility on dark surfaces)
         * `HLouisSans-Light.ttf`: wght=390 (optical weight matching NotoSans-Regular on light surfaces)
     - Bakes OpenType features directly into default `cmap` (since egui/ab_glyph does not run GSUB):
         * `tnum` (tabular numerals 0-9 -> identical advance width, zero timecode/column jitter)
         * `cv02`/`cv03`/`cv04` chained after `tnum` (open-aperture 4/6/9: `four.tf.ss01`, etc.)
         * `cv05` (tailed lowercase `l` -> disambiguates 1 / l / I)
         * `cv08` (serifed uppercase `I` & accented variants -> disambiguates 1 / l / I)
         * `colon.case` for `:` (optically centered timecode colon `0:01:50.38`)
     - Balanced compact vertical metrics (asc=1984, desc=-494 on upm=2048 -> 1.210em) identical across
       both weights so compact 1*H / (2/3)*H / 0.5*H bars center cleanly without clipping Vietnamese
       stacked diacritics or causing layout shifts when switching between Light and Dark themes.
     - Retains 100% ASCII, Latin-1/Ext-A/Ext-B/Vietnamese (precomposed + combining), Greek,
       Cyrillic, punctuation, arrows, math, box/geometric/UI symbols.
  2. HLouis Mono (`HLouisMono-Regular.ttf`):
     - Derived from JetBrains Mono Regular with `zero` (dotted/slashed 0) baked into default `cmap`
       for unmistakable ASS hex colors (`&H00FF00&`) and tag parameters (`{\pos(640,360)\k45}`).
     - Harmonized vertical metrics (`asc=960, desc=-250` on upm=1000 -> 1.210em, matching HLouis Sans).
     - Retains 100% ASCII, Latin/Vietnamese (precomposed + combining), Greek, Cyrillic, UI symbols.
"""

from __future__ import annotations

import argparse
from pathlib import Path
from fontTools.subset import Options as SubsetOptions, Subsetter
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont


# Unicode ranges kept for a compact, complete subtitle-editor font bundle.
KEEP_UNICODE_RANGES: list[tuple[int, int]] = [
    (0x0020, 0x007E),  # Basic Latin (ASCII)
    (0x00A0, 0x024F),  # Latin-1 Supplement, Latin Extended-A, Latin Extended-B (incl. Ä‚ Ä Æ  Æ¯)
    (0x02B0, 0x036F),  # Spacing Modifier Letters + Combining Diacritical Marks (Vietnamese NFD)
    (0x0370, 0x04FF),  # Greek, Coptic, Cyrillic
    (0x1E00, 0x1EFF),  # Latin Extended Additional (100% precomposed Vietnamese áº¦ á»¯ á»™ á»† á»ž á»°...)
    (0x2000, 0x206F),  # General Punctuation (â€” â€“ â€¦ Â· â€¢)
    (0x20A0, 0x20CF),  # Currency Symbols (â‚« â‚¬ Â£ Â¥)
    (0x2100, 0x22FF),  # Letterlike, Number Forms, Arrows, Mathematical Operators
    (0x2300, 0x23FF),  # Misc Technical (âŒ˜ âŒ« âŽ â¸ â¹)
    (0x2500, 0x26FF),  # Box Drawing, Block Elements, Geometric Shapes, Misc Symbols (â–¡ â— â˜€ â™ª)
    (0x2700, 0x27BF),  # Dingbats (âœ“ âœ•)
    (0xFB00, 0xFB06),  # Alphabetic Presentation Forms (ligature fallbacks)
    (0xFEFF, 0xFEFF),  # BOM / ZWNBSP
    (0xFFFD, 0xFFFD),  # Replacement Character
]


def _build_keep_unicodes() -> list[int]:
    out: list[int] = []
    for lo, hi in KEEP_UNICODE_RANGES:
        out.extend(range(lo, hi + 1))
    return out


def _collect_single_sub_map(font: TTFont, tag: str) -> dict[str, str]:
    mapping: dict[str, str] = {}
    if "GSUB" not in font or not font["GSUB"].table.FeatureList:
        return mapping
    gsub = font["GSUB"].table
    for fr in gsub.FeatureList.FeatureRecord:
        if fr.FeatureTag != tag:
            continue
        for li in fr.Feature.LookupListIndex:
            lk = gsub.LookupList.Lookup[li]
            for st in lk.SubTable:
                if hasattr(st, "mapping"):
                    for src, dst in st.mapping.items():
                        mapping[src] = dst
    return mapping


def _bake_cmap_substitutions(
    font: TTFont,
    feature_tags: list[str],
    *,
    only_codepoints: set[int] | None = None,
    explicit_cp_glyph: dict[int, str] | None = None,
) -> dict[int, tuple[str, str]]:
    """Apply GSUB SingleSubst feature chain directly into all Unicode cmap subtables."""
    glyph_set = set(font.getGlyphOrder())
    maps = [_collect_single_sub_map(font, t) for t in feature_tags]
    best = font.getBestCmap()
    changes: dict[int, tuple[str, str]] = {}

    for cp, orig_g in best.items():
        if only_codepoints is not None and cp not in only_codepoints:
            continue
        cur = orig_g
        for mp in maps:
            if cur in mp and mp[cur] in glyph_set:
                cur = mp[cur]
        if cur != orig_g:
            changes[cp] = (orig_g, cur)

    if explicit_cp_glyph:
        for cp, dst in explicit_cp_glyph.items():
            if cp in best and dst in glyph_set and best[cp] != dst:
                changes[cp] = (best[cp], dst)

    for table in font["cmap"].tables:
        if not table.isUnicode():
            continue
        for cp, (_old, new_g) in changes.items():
            if cp in table.cmap:
                table.cmap[cp] = new_g
    return changes


def _rewrite_name_table(
    font: TTFont,
    family: str,
    subfamily: str,
    ps_name: str,
    version_str: str,
    copyright_str: str,
    description_str: str,
) -> None:
    name_tbl = font["name"]
    full_name = f"{family} {subfamily}" if subfamily != "Regular" else family
    unique_id = f"{version_str};HLOUIS;{ps_name}"
    entries = {
        0: copyright_str,
        1: family,
        2: subfamily,
        3: unique_id,
        4: full_name,
        5: f"Version {version_str}",
        6: ps_name,
        9: "HLouisSub Contributors",
        10: description_str,
        11: "https://github.com/suppercop/hlouis-sub-edit",
        13: "SIL Open Font License 1.1 (https://openfontlicense.org)",
        14: "https://openfontlicense.org",
        16: family,
        17: subfamily,
    }
    # Keep only standard Windows Unicode BMP (3,1,0x409) and Mac Roman (1,0,0) records.
    name_tbl.names = []
    for nid, val in entries.items():
        name_tbl.setName(val, nid, 3, 1, 0x0409)
        name_tbl.setName(val, nid, 1, 0, 0)


def _subset_font(font: TTFont) -> None:
    opts = SubsetOptions()
    opts.layout_features = ["kern", "mark", "mkmk", "ccmp", "locl"]
    opts.hinting = True
    opts.name_IDs = ["*"]
    opts.name_legacy = True
    opts.name_languages = ["*"]
    opts.notdef_glyph = True
    opts.notdef_outline = True
    opts.recalc_bounds = True
    opts.recalc_timestamp = False
    opts.drop_tables += ["DSIG"]
    subsetter = Subsetter(options=opts)
    subsetter.populate(unicodes=_build_keep_unicodes())
    subsetter.subset(font)


def build_hlouis_sans(
    src_inter_vf: Path,
    dst_path: Path,
    *,
    weight: float = 430.0,
    subfamily: str = "Regular",
    ps_name: str = "HLouisSans-Regular",
    weight_class: int = 400,
) -> None:
    font = TTFont(src_inter_vf)
    # 1. Instantiate variable font at small-UI optical size (14pt) and requested optical weight
    #    (430.0 for Dark themes, 390.0 for Light themes).
    instantiateVariableFont(font, {"opsz": 14.0, "wght": weight}, inplace=True)

    # 2. Bake tabular digits (0..9) + open-aperture 4/6/9 (cv02/cv03/cv04) ONLY on digits,
    #    keeping brackets/parens proportional for clean UI prose!
    digit_cps = {ord(ch) for ch in "0123456789"}
    _bake_cmap_substitutions(font, ["tnum", "cv02", "cv03", "cv04"], only_codepoints=digit_cps)

    # 3. Bake tailed lowercase `l` (cv05) and serifed uppercase `I` (cv08) across Latin & Vietnamese.
    _bake_cmap_substitutions(font, ["cv05", "cv08"])

    # 4. Optically center `:` (colon) if `colon.case` exists so timecodes `0:01:50.38` look razor-balanced.
    glyphs = set(font.getGlyphOrder())
    if "colon.case" in glyphs:
        _bake_cmap_substitutions(font, [], explicit_cp_glyph={ord(":"): "colon.case"})

    # 5. Enforce exact compact vertical metrics (1.210em total -> clean vertical centering in 1*H / 2/3*H / 1/2*H).
    font["hhea"].ascent = 1984
    font["hhea"].descent = -494
    font["hhea"].lineGap = 0
    os2 = font["OS/2"]
    os2.sTypoAscender = 1984
    os2.sTypoDescender = -494
    os2.sTypoLineGap = 0
    os2.usWinAscent = 1984
    os2.usWinDescent = 494
    os2.fsSelection |= 1 << 7  # USE_TYPO_METRICS
    os2.usWeightClass = weight_class

    # 6. Verify all digits 0-9 share one identical tabular advance width.
    cm = font.getBestCmap()
    hmtx = font["hmtx"]
    widths = {d: hmtx[cm[ord(d)]][0] for d in "0123456789"}
    if len(set(widths.values())) != 1:
        raise RuntimeError(f"HLouis Sans digits are not tabular: {widths}")

    # 7. Rename cleanly under SIL OFL 1.1 and subset to compact subtitle-editor repertoire.
    weight_int = int(round(weight))
    _rewrite_name_table(
        font,
        family="HLouis Sans",
        subfamily=subfamily,
        ps_name=ps_name,
        version_str="1.000",
        copyright_str="Copyright 2020 The Inter Project Authors; HLouis Sans derivative (SIL OFL 1.1)",
        description_str=(
            f"Custom subtitle-editor UI font derived from Inter (opsz=14, wght={weight_int}) with baked "
            "tabular digits, disambiguated 1/l/I, centered timecode colon, and full Vietnamese support."
        ),
    )
    _subset_font(font)
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    font.save(dst_path)

    # Final verification readback
    check = TTFont(dst_path)
    ccm = check.getBestCmap()
    chmtx = check["hmtx"]
    d_adv = [chmtx[ccm[ord(d)]][0] for d in "0123456789"]
    assert len(set(d_adv)) == 1, f"Post-subset digits not tabular: {d_adv}"
    print(
        f"BUILT {dst_path.name}: {dst_path.stat().st_size:,} bytes, "
        f"{len(check.getGlyphOrder())} glyphs, wght={weight_int}, digit_adv={d_adv[0]}, "
        f"l={ccm[ord('l')]}, I={ccm[ord('I')]}, :={ccm[ord(':')]}"
    )


def build_hlouis_mono(src_jbmono: Path, dst_path: Path) -> None:
    font = TTFont(src_jbmono)

    # 1. Bake dotted/slashed zero (`zero`) into default cmap for ASS hex color & tag clarity.
    _bake_cmap_substitutions(font, ["zero"], only_codepoints={ord("0")})

    # 2. Harmonize vertical metrics to exact 1.210em matching HLouis Sans (upm=1000: 960 / -250).
    font["hhea"].ascent = 960
    font["hhea"].descent = -250
    font["hhea"].lineGap = 0
    os2 = font["OS/2"]
    os2.sTypoAscender = 960
    os2.sTypoDescender = -250
    os2.sTypoLineGap = 0
    os2.usWinAscent = 960
    os2.usWinDescent = 250
    os2.fsSelection |= 1 << 7  # USE_TYPO_METRICS
    os2.usWeightClass = 400

    # 3. Rename cleanly under SIL OFL 1.1 and subset to compact subtitle-editor repertoire.
    _rewrite_name_table(
        font,
        family="HLouis Mono",
        subfamily="Regular",
        ps_name="HLouisMono-Regular",
        version_str="1.000",
        copyright_str="Copyright 2020 The JetBrains Mono Project Authors; HLouis Mono derivative (SIL OFL 1.1)",
        description_str=(
            "Custom subtitle-editor monospace font derived from JetBrains Mono with baked distinct "
            "zero, harmonized 1.21em metrics matching HLouis Sans, and full Vietnamese support."
        ),
    )
    _subset_font(font)
    dst_path.parent.mkdir(parents=True, exist_ok=True)
    font.save(dst_path)

    # Final verification readback
    check = TTFont(dst_path)
    ccm = check.getBestCmap()
    chmtx = check["hmtx"]
    d_adv = [chmtx[ccm[ord(d)]][0] for d in "0123456789"]
    assert len(set(d_adv)) == 1, f"Post-subset mono digits not uniform: {d_adv}"
    print(
        f"BUILT {dst_path.name}: {dst_path.stat().st_size:,} bytes, "
        f"{len(check.getGlyphOrder())} glyphs, mono_adv={d_adv[0]}, "
        f"0={ccm[ord('0')]}"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description="Build HLouis Sans (Regular & Light) & HLouis Mono OFL fonts.")
    ap.add_argument("--inter-vf", required=True, type=Path)
    ap.add_argument("--jb-mono", type=Path, default=None)
    ap.add_argument("--out-dir", required=True, type=Path)
    ap.add_argument(
        "--only-sans-light",
        action="store_true",
        help="Generate only HLouisSans-Light.ttf without overwriting Regular or Mono.",
    )
    args = ap.parse_args()
    if not args.only_sans_light:
        build_hlouis_sans(
            args.inter_vf,
            args.out_dir / "HLouisSans-Regular.ttf",
            weight=430.0,
            subfamily="Regular",
            ps_name="HLouisSans-Regular",
            weight_class=400,
        )
    build_hlouis_sans(
        args.inter_vf,
        args.out_dir / "HLouisSans-Light.ttf",
        weight=390.0,
        subfamily="Light",
        ps_name="HLouisSans-Light",
        weight_class=390,
    )
    if not args.only_sans_light and args.jb_mono is not None:
        build_hlouis_mono(args.jb_mono, args.out_dir / "HLouisMono-Regular.ttf")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
