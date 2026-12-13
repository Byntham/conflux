import argparse
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

parser = argparse.ArgumentParser(description="Build the dashboard font with fontTools and Brotli")
parser.add_argument("source", type=Path, help="Sofia Sans 4.101 variable TTF")
parser.add_argument("output", type=Path, help="Output WOFF2 path")
args = parser.parse_args()

font = TTFont(args.source, recalcTimestamp=False)
if font["name"].getDebugName(1) != "Sofia Sans" or font["name"].getDebugName(5) != "Version 4.101":
    raise SystemExit("Expected Sofia Sans 4.101 variable TTF")

instantiateVariableFont(font, {"wght": (400, 800)}, inplace=True)
options = subset.Options()
options.notdef_outline = True
options.name_IDs += [13, 14]
options.layout_features = "kern mark mkmk ccmp locl calt liga tnum pnum case ss01 ss02".split()
subsetter = subset.Subsetter(options)
subsetter.populate(unicodes=subset.parse_unicodes(
    "0020-007E,00A0-017F,2013,2014,2018,2019,201C,201D,2022,2026,2039,203A,2190-2193,2212,2248,20AC"
))
subsetter.subset(font)
license_path = Path(__file__).resolve().parents[1] / "src/dashboard.woff2.LICENSE"
font["name"].setName(license_path.read_text(encoding="utf-8"), 13, 3, 1, 0x409)
font.flavor = "woff2"
font.save(args.output)
