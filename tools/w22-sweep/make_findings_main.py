"""Build FINDINGS-main.md from the sweep's findings.tsv.

    python tools/w22-sweep/make_findings_main.py <sweep-out-dir> [--base <sha>] [--runtime <s>]

Groups the per-combination rows of findings.tsv into distinct findings, maps each one to the
real-app baseline defects D1-D19 (W22-GUI-QA/baseline/REPORT.md), and lists the (check, screen)
pairs that have findings on main (the MAIN_KNOWN list of crates/ui-shell/tests/w22_sweep.rs).
"""

import argparse
import collections
import csv
import re
import sys
from pathlib import Path

# (D#, short description, predicate on (check, screen, detail)) - first match wins per finding.
D_RULES = [
    ("D1", "Video menu cut at the bottom, not scrollable",
     lambda c, s, d: s == "menu:video" and c in ("menu-unreachable", "outside-window", "text-clipped")),
    ("D2", "Menu popup pushed over the app caption bar / Subtitle menu cut",
     lambda c, s, d: s.startswith("menu:") and (c == "layer-order" or c in ("menu-unreachable", "outside-window", "text-clipped"))),
    ("D3", "Preferences covers the app caption bar and its X",
     lambda c, s, d: s.startswith("prefs:") and c == "layer-order" and "caption" in d),
    ("D4", "Hotkeys / Style Editor / other dialogs cover the caption buttons",
     lambda c, s, d: s.startswith("dialog:") and c == "layer-order" and "caption" in d),
    ("D5", "Style Editor wider than the window, Help / group borders cut",
     lambda c, s, d: s.startswith("dialog:style-editor") and c in ("outside-window", "text-clipped")),
    ("D6", "Edit-box toolbar row overflows (Effect, Time/Frame, Actor)",
     lambda c, s, d: s == "main" and c in ("outside-window", "text-clipped") and "grid cell" not in d),
    ("D8", "Selected grid row hard to see (state colour < 3:1)",
     lambda c, s, d: c == "theme-identity" and ("grid row" in d or "selection vs panel" in d)),
    ("D9", "CPS warning / error text < 4.5:1",
     lambda c, s, d: c == "text-contrast" and "CPS" in d),
    ("D10", "Secondary text on selected rows < 4.5:1",
     lambda c, s, d: c == "text-contrast" and "on selection" in d or "on selected grid row" in d),
    ("D11", "Aqua Splash only recolours accents",
     lambda c, s, d: c == "theme-identity" and "Aqua Splash" in d),
    ("D14", "Secondary / placeholder text < 4.5:1",
     lambda c, s, d: c == "text-contrast"),
    ("D15", "Dialog not re-centred after maximize",
     lambda c, s, d: c == "dialog-position"),
    ("D16", "Main window loses icons after a dialog",
     lambda c, s, d: c == "main-after-dialog"),
    ("D17", "English text left in the Vietnamese UI",
     lambda c, s, d: c == "untranslated"),
    ("D19", "Grid cells cut without an ellipsis",
     lambda c, s, d: c == "text-clipped" and "grid cell" in d),
]

ALL_D = {
    "D1": "Video menu cut, not scrollable (K1)",
    "D2": "Menu popup over the caption bar; Subtitle menu cut",
    "D3": "Preferences over the caption bar / app X (K2)",
    "D4": "Hotkeys / Style Editor over the caption buttons",
    "D5": "Style Editor wider than the window",
    "D6": "Edit-box toolbar row overflows",
    "D7": "Edit-box text area shrinks to one line",
    "D8": "Dark: selected grid row 1.19:1",
    "D9": "CPS warning text < 4.5:1",
    "D10": "Hotkeys selected row secondary text",
    "D11": "Aqua Splash only recolours accents",
    "D12": "Eye Comfort 100 % turns the UI sepia, selection 1.11:1",
    "D13": "Advanced tooltip covers the row below",
    "D14": "Secondary / placeholder text < 4.5:1",
    "D15": "Preferences not re-centred after maximize",
    "D16": "Toolbar icons missing after the recovery dialog",
    "D17": "Vietnamese terminology / untranslated labels",
    "D18": "Small alignment differences (menus, group widths, Preferences height)",
    "D19": "Grid Style column cut without an ellipsis",
}

NOT_DETECTABLE = {
    "D7": "the edit box is laid out headless at its real height; a one-line squeeze was not reproduced (no text row is cut vertically on `main`). Real-app check stays with G4.",
    "D13": "tooltips need a 0.5 s hover; the sweep does not hover widgets (layer-order is checked for combo lists instead).",
    "D16": "headless keeps the icon atlas; `main-after-dialog` compares icon counts before / after each dialog and found no loss, so the defect is in the native window / texture path, not in the shell layout.",
    "D18": "alignment taste (tick side, popup x offset, group widths, page height) has no pass / fail rule.",
}


def d_of(check, screen, detail):
    if check == "theme-identity" and "AquaEye100" in detail:
        return "D12"
    for d, _, pred in D_RULES:
        try:
            if pred(check, screen, detail):
                return d
        except Exception:  # noqa: BLE001 - a rule never aborts the report
            continue
    return ""


def strip_coords(text):
    text = re.sub(r"\(-?\d+,-?\d+\)", "", text)
    text = re.sub(r"\d+x\d+@", "", text)
    text = re.sub(r"visible \d+x\d+", "visible", text)
    text = re.sub(r"centre\s+vs window centre\s+", "centre vs window centre ", text)
    return re.sub(r"\s+", " ", text).strip()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out_dir")
    ap.add_argument("--base", default="61af834")
    ap.add_argument("--runtime", default="")
    a = ap.parse_args()
    out = Path(a.out_dir)
    rows = []
    with open(out / "findings.tsv", encoding="utf-8", newline="") as f:
        for r in csv.DictReader(f, delimiter="\t", quoting=csv.QUOTE_NONE):
            rows.append(r)

    groups = collections.OrderedDict()
    for r in rows:
        screen = r["screen"]
        theme = r["combo"].split("-")[0]
        key = (r["check"], screen, r.get("key") or strip_coords(r["detail"]))
        g = groups.setdefault(key, {"combos": [], "owner": r["owner"], "detail": r["detail"]})
        g["combos"].append(r["combo"])
        g.setdefault("themes", set()).add(theme)

    by_check = collections.Counter()
    by_check_raw = collections.Counter()
    by_owner = collections.Counter()
    by_d = collections.defaultdict(lambda: [0, 0])
    for (check, screen, det), g in groups.items():
        by_check[check] += 1
        by_check_raw[check] += len(g["combos"])
        by_owner[g["owner"]] += 1
        full = g["detail"]
        d = d_of(check, screen, full + " " + " ".join(sorted(g["themes"])) if check == "theme-identity" else full)
        g["d"] = d
        if d:
            by_d[d][0] += 1
            by_d[d][1] += len(g["combos"])

    pairs = sorted({(c, s.split("+")[0]) for (c, s, _) in groups})

    md = []
    md.append(f"# W22 G3 headless sweep - findings on main {a.base}\n")
    md.append("Matrix: 3 themes (Light, Dark, Aqua Splash) x 2 languages (EN, VI) x 3 sizes "
              "(min 840x520, work 1280x800, max 1440x900 lp) x 4 scales (1.0, 1.25, 1.5, 2.0) = 72, "
              "+ 6 below-minimum combinations (725x485 lp at 2.0, every theme / language), "
              "+ 24 Eye Comfort 100 % on Aqua Splash (EN/VI x 3 sizes x 4 scales) = 102 combinations.\n")
    md.append("Screens per combination: main (grid with long Vietnamese text, edit box, audio + video panels), "
              "9 top menus, 6 Preferences pages, Hotkeys, Style Editor, Style Manager, Export, Properties, "
              "MKV import, Choose Encoding, Crash Recovery, plus the first combo list of main and each dialog. "
              "Not reachable headless: native Open / Save / Save As / Import file pickers (OS dialogs, rfd).\n")
    total_raw = len(rows)
    md.append(f"Distinct findings: **{len(groups)}** (raw rows, one per combination: {total_raw})."
              + (f" Runtime: {a.runtime}." if a.runtime else "") + "\n")
    md.append("Raw rows are in `findings.tsv`; `FINDINGS.md` is the same data grouped by the test itself. "
              "PNG evidence: `ref_*` = reference set (EN, 1280x800, 100 %) per theme, `fail_*` = first "
              "combination of each new finding (capped at 25 per theme/language pass).\n")

    md.append("## Counts\n")
    md.append("| check | likely owner | distinct | raw |\n|---|---|---|---|")
    owners = {"text-contrast": "G1", "control-contrast": "G1", "theme-identity": "G1"}
    for c in sorted(by_check):
        md.append(f"| {c} | {owners.get(c, 'G2')} | {by_check[c]} | {by_check_raw[c]} |")
    md.append("")
    md.append("| owner | distinct |\n|---|---|")
    for o in sorted(by_owner):
        md.append(f"| {o} | {by_owner[o]} |")
    md.append("")

    md.append("## Real-app defects D1-D19 (W22-GUI-QA/baseline/REPORT.md)\n")
    md.append("| D# | real-app defect | headless sweep | distinct / raw |\n|---|---|---|---|")
    for d, desc in ALL_D.items():
        if d in by_d:
            n, raw = by_d[d]
            md.append(f"| {d} | {desc} | caught | {n} / {raw} |")
        elif d in NOT_DETECTABLE:
            md.append(f"| {d} | {desc} | NOT detected: {NOT_DETECTABLE[d]} | - |")
        else:
            md.append(f"| {d} | {desc} | NOT detected (no matching finding) | - |")
    md.append("")

    md.append("## Findings (distinct; most widespread first)\n")
    md.append("Owner: G1 = colours / Eye Comfort, G2 = layout / i18n / menus / modals. "
              "`combo` = first combination + how many more show the same finding.\n")
    md.append("| combo | screen | check | detail | D# | likely owner |\n|---|---|---|---|---|---|")
    items = sorted(groups.items(), key=lambda kv: (-len(kv[1]["combos"]), kv[0]))
    for (check, screen, _), g in items:
        n = len(g["combos"])
        combo = g["combos"][0] + (f" (+{n - 1} more)" if n > 1 else "")
        det = g["detail"].replace("|", "\\|")
        md.append(f"| {combo} | {screen} | {check} | {det} | {g['d']} | {g['owner']} |")
    md.append("")

    md.append("## (check, screen) pairs with findings on main = `MAIN_KNOWN`\n")
    md.append("The default CI run fails only on a finding outside these pairs; "
              "`HLOUIS_W22_SWEEP_STRICT=1` fails on any finding.\n")
    md.append("```")
    for c, s in pairs:
        md.append(f'("{c}", "{s}"),')
    md.append("```")
    (out / "FINDINGS-main.md").write_text("\n".join(md) + "\n", encoding="utf-8")
    print(f"{len(groups)} distinct, {total_raw} raw, {len(pairs)} pairs -> {out / 'FINDINGS-main.md'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
