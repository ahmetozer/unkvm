#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Ahmet OZER

"""Draws the unkvm icons into web/public (needs Pillow). Run: python3 web/scripts/make-icons.py
The committed PNGs are the output; this is only needed to change the design."""
import os
from PIL import Image, ImageDraw

BG, FG = (14, 16, 19, 255), (91, 157, 255, 255)
OUT = os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', 'public')
S = 1024  # drawn at 1024 and scaled down

def draw(full_bleed: bool, scale: float) -> Image.Image:
    im = Image.new('RGBA', (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    if full_bleed:
        d.rectangle([0, 0, S, S], fill=BG)
    else:
        d.rounded_rectangle([0, 0, S - 1, S - 1], radius=S * 0.22, fill=BG)
    c = S / 2
    def p(x, y): return (c + (x - 512) * scale, c + (y - 512) * scale)
    w = 56 * scale
    # monitor
    d.rounded_rectangle([*p(212, 240), *p(812, 640)], radius=48 * scale, outline=FG, width=int(w))
    # stand
    d.rectangle([*p(484, 640), *p(540, 740)], fill=FG)
    d.rounded_rectangle([*p(352, 730), *p(672, 786)], radius=28 * scale, fill=FG)
    # caret prompt ">_" on the screen
    d.line([p(340, 360), p(430, 440), p(340, 520)], fill=FG, width=int(w * 0.9), joint='curve')
    d.rounded_rectangle([*p(480, 500), *p(640, 540)], radius=20 * scale, fill=FG)
    return im

def save(im, name, size):
    im.resize((size, size), Image.LANCZOS).save(os.path.join(OUT, name), optimize=True)

any_ = draw(False, 1.0)
save(any_, 'icon-192.png', 192)
save(any_, 'icon-512.png', 512)
save(draw(True, 0.78), 'icon-maskable-512.png', 512)
save(draw(True, 1.0), 'apple-touch-icon.png', 180)  # iOS rounds the corners itself
