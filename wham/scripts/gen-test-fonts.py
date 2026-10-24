#!/usr/bin/env python3
"""Generate wham's synthetic test fonts into crates/wham-font/tests/fonts.

Wham ships no product fonts. These fonts are drawn here from rectangles, so they carry no
third-party licence and are dual licensed MIT OR Apache-2.0 with the rest of wham.

Run: PYTHONPATH=<dir with fontTools and brotli> python3 wham/scripts/gen-test-fonts.py
Glyphs: .notdef space A V B f i fi (fi only in the static fonts). Units per em: 1000.
Features (static fonts): kern pair A V = -120, liga f i -> fi.

WhamTest-Axes.ttf is a variable font with the axes wght, wdth, slnt and the custom axis WHAM,
the features kern, liga, tnum, smcp and ss01, and Hebrew and Greek letters for bidi and script
tests. Advances at the default location: A V B 600, f 350, i 300, a 500, a.sc 400, 1 300, 2 500,
1.tnum 500, B.ss01 900, alef 600, bet 500, alpha 550.
"""
import os, sys
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.pens.t2CharStringPen import T2CharStringPen
from fontTools.feaLib.builder import addOpenTypeFeaturesFromString
from fontTools.designspaceLib import DesignSpaceDocument, AxisDescriptor, SourceDescriptor
from fontTools import varLib
from fontTools.ttLib import TTFont

OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "crates", "wham-font", "tests", "fonts")
FEA = """
feature kern { pos A V -120; } kern;
feature liga { sub f i by fi; } liga;
"""

def widths(weight, italic=False):
    # advance of A, V, B, f, i, space by weight; ink inset grows with weight
    a = {100: 500, 400: 600, 700: 700, 900: 800}[weight]
    return {"space": 300, "A": a, "V": a, "B": a, "f": 350, "i": 300 + (weight // 100) * 10, "fi": 620}

def rect(pen, x0, x1, h, skew=0):
    pen.moveTo((x0, 0)); pen.lineTo((x0 + skew, h)); pen.lineTo((x1 + skew, h)); pen.lineTo((x1, 0)); pen.closePath()

def glyph_order(ligature):
    order = [".notdef", "space", "A", "V", "B", "f", "i"]
    return order + (["fi"] if ligature else [])

def build(family, style, weight, italic, cff=False, ligature=True, fea=True):
    w = widths(weight)
    order = glyph_order(ligature)
    fb = FontBuilder(1000, isTTF=not cff)
    fb.setupGlyphOrder(order)
    fb.setupCharacterMap({0x20: "space", 0x41: "A", 0x56: "V", 0x42: "B", 0x66: "f", 0x69: "i"})
    skew = 150 if italic else 0
    inset = 40 + weight // 20
    shapes = {}
    for g in order:
        pen = T2CharStringPen(w.get(g, 500), None) if cff else TTGlyphPen(None)
        if g == "space":
            pass
        else:
            adv = w.get(g, 500)
            rect(pen, inset, max(inset + 10, adv - inset), 700, skew)
        shapes[g] = pen.getCharString() if cff else pen.glyph()
    if cff:
        fb.setupCFF(family.replace(" ", "") + "-" + style, {"FullName": family + " " + style}, shapes, {})
    else:
        fb.setupGlyf(shapes)
    fb.setupHorizontalMetrics({g: (w.get(g, 500), 0) for g in order})
    fb.setupHorizontalHeader(ascent=800, descent=-200)
    fb.setupNameTable({"familyName": family, "styleName": style})
    fb.setupOS2(usWeightClass=weight, sTypoAscender=800, sTypoDescender=-200, sTypoLineGap=0,
                usWinAscent=800, usWinDescent=200, fsSelection=0x01 if italic else 0x40)
    fb.setupPost()
    if italic:
        fb.font["head"].macStyle |= 2
        fb.font["post"].italicAngle = -8
    font = fb.font
    if fea:
        addOpenTypeFeaturesFromString(font, FEA if ligature else FEA.split("\n")[1])
    return font

def variable():
    ds = DesignSpaceDocument()
    ax = AxisDescriptor(); ax.name = "weight"; ax.tag = "wght"; ax.minimum = 100; ax.default = 400; ax.maximum = 900
    ds.addAxis(ax)
    tmp = os.path.join(OUT, ".master")
    os.makedirs(tmp, exist_ok=True)
    for wt in (100, 400, 900):
        f = build("Wham Test Var", "Master%d" % wt, wt, False, ligature=False, fea=False)
        p = os.path.join(tmp, "m%d.ttf" % wt); f.save(p)
        s = SourceDescriptor(); s.path = p; s.location = {"weight": wt}; s.familyName = "Wham Test Var"; s.styleName = "m%d" % wt
        ds.addSource(s)
    vf, _, _ = varLib.build(ds)
    addOpenTypeFeaturesFromString(vf, FEA.split("\n")[1])
    for wt in (100, 400, 900):
        os.remove(os.path.join(tmp, "m%d.ttf" % wt))
    os.rmdir(tmp)
    return vf

AXES_FEA = """
feature kern { pos A V -120; } kern;
feature liga { sub f i by fi; } liga;
feature tnum { sub one by one.tnum; } tnum;
feature smcp { sub a by a.sc; } smcp;
feature ss01 { sub B by B.ss01; } ss01;
"""
AXES_ORDER = [".notdef", "space", "A", "V", "B", "f", "i", "fi", "a", "a.sc", "one", "two",
              "one.tnum", "B.ss01", "alef", "bet", "alpha"]
AXES_CMAP = {0x20: "space", 0x41: "A", 0x56: "V", 0x42: "B", 0x66: "f", 0x69: "i", 0x61: "a",
             0x31: "one", 0x32: "two", 0x5D0: "alef", 0x5D1: "bet", 0x3B1: "alpha"}

def axes_master(name, wdth=100, wght=400, whm=0, slnt=0):
    # wdth scales the A V B advance, wght adds to B, WHAM widens i, slnt skews the ink.
    scale = wdth / 100.0
    adv = {".notdef": 500, "space": 300, "A": 600 * scale, "V": 600 * scale,
           "B": 600 * scale + (wght - 400) / 5.0, "f": 350, "i": 300 + 200 * whm / 1000.0,
           "fi": 620, "a": 500, "a.sc": 400, "one": 300, "two": 500, "one.tnum": 500,
           "B.ss01": 900, "alef": 600, "bet": 500, "alpha": 550}
    adv = {g: int(round(v)) for g, v in adv.items()}
    fb = FontBuilder(1000, isTTF=True)
    fb.setupGlyphOrder(AXES_ORDER)
    fb.setupCharacterMap(AXES_CMAP)
    skew = int(round(-slnt * 12.5))
    shapes = {}
    for g in AXES_ORDER:
        pen = TTGlyphPen(None)
        if g != "space":
            rect(pen, 40, max(50, adv[g] - 40), 700, skew)
        shapes[g] = pen.glyph()
    fb.setupGlyf(shapes)
    fb.setupHorizontalMetrics({g: (adv[g], 0) for g in AXES_ORDER})
    fb.setupHorizontalHeader(ascent=800, descent=-200)
    fb.setupNameTable({"familyName": "Wham Test Axes", "styleName": name})
    fb.setupOS2(usWeightClass=400, sTypoAscender=800, sTypoDescender=-200, sTypoLineGap=0,
                usWinAscent=800, usWinDescent=200, fsSelection=0x40)
    fb.setupPost()
    return fb.font

def axes_font():
    ds = DesignSpaceDocument()
    for name, tag, lo, df, hi in (("weight", "wght", 100, 400, 900), ("width", "wdth", 75, 100, 125),
                                  ("slant", "slnt", -12, 0, 0), ("wham", "WHAM", 0, 0, 1000)):
        ax = AxisDescriptor(); ax.name = name; ax.tag = tag
        ax.minimum = lo; ax.default = df; ax.maximum = hi
        ds.addAxis(ax)
    tmp = os.path.join(OUT, ".master")
    os.makedirs(tmp, exist_ok=True)
    masters = [("default", {}), ("w100", {"wght": 100}), ("w900", {"wght": 900}),
               ("wd75", {"wdth": 75}), ("wd125", {"wdth": 125}),
               ("sl12", {"slnt": -12}), ("wh1000", {"whm": 1000})]
    loc_names = {"wght": "weight", "wdth": "width", "slnt": "slant", "whm": "wham"}
    for name, kw in masters:
        f = axes_master(name, **{k: v for k, v in kw.items()})
        path = os.path.join(tmp, name + ".ttf"); f.save(path)
        s = SourceDescriptor(); s.path = path; s.familyName = "Wham Test Axes"; s.styleName = name
        loc = {"weight": 400, "width": 100, "slant": 0, "wham": 0}
        for k, v in kw.items():
            loc[loc_names[k]] = v
        s.location = loc
        ds.addSource(s)
    vf, _, _ = varLib.build(ds)
    addOpenTypeFeaturesFromString(vf, AXES_FEA)
    for name, _ in masters:
        os.remove(os.path.join(tmp, name + ".ttf"))
    os.rmdir(tmp)
    return vf

def save(font, name, flavor=None):
    font.flavor = flavor
    font.save(os.path.join(OUT, name))
    print("wrote", name)

os.makedirs(OUT, exist_ok=True)
save(build("Wham Test", "Regular", 400, False), "WhamTest-Regular.ttf")
save(build("Wham Test", "Bold", 700, False), "WhamTest-Bold.ttf")
save(build("Wham Test", "Italic", 400, True), "WhamTest-Italic.ttf")
save(build("Wham Test", "Regular", 400, False, cff=True), "WhamTest-Regular.otf")
save(TTFont(os.path.join(OUT, "WhamTest-Regular.ttf")), "WhamTest-Regular.woff2", "woff2")
vf = variable()
save(vf, "WhamTest-Var.ttf")
save(TTFont(os.path.join(OUT, "WhamTest-Var.ttf")), "WhamTest-Var.woff2", "woff2")
save(axes_font(), "WhamTest-Axes.ttf")
