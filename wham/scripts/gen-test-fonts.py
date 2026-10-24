#!/usr/bin/env python3
"""Generate wham's synthetic test fonts into crates/wham-font/tests/fonts.

Wham ships no product fonts. These fonts are drawn here from rectangles, so they carry no
third-party licence and are dual licensed MIT OR Apache-2.0 with the rest of wham.

Run: PYTHONPATH=<dir with fontTools and brotli> python3 wham/scripts/gen-test-fonts.py
Glyphs: .notdef space A V B f i fi (fi only in the static fonts). Units per em: 1000.
Features (static fonts): kern pair A V = -120, liga f i -> fi.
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
