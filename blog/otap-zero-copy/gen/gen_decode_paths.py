#!/usr/bin/env python3
"""Decode/encode paths for OTLP and OTAP.

The middle column shows three in-memory representations: Protobuf message
objects, pass-through OTLP bytes, and Arrow record batches. Each arrow names
the operation that preserves or converts the layout.

Color coding (matches gen_otlp_bytes.py):
    green  = resource attributes
    purple = scope attributes
    blue   = log record fields
    orange = log attributes
"""

from __future__ import annotations
import argparse
from pathlib import Path

THIS_DIR = Path(__file__).resolve().parent
DEFAULT_OUT = THIS_DIR.parent / "decode-paths.svg"

# --------------------------------------------------------------- canvas
W, H = 1920, 1080

# --------------------------------------------------------------- palette
# Mirrors obssummit_assets/gen/gen_otlp_bytes.py SECTION_COLORS.
RES   = ("#cfe8d4", "#5fa572")   # resource attrs (green)
SCOPE = ("#c9b6dd", "#7d4fa0")   # scope attrs (purple)
LOG   = ("#cfe0f7", "#3f7ad6")   # log fields (blue)
ATTR  = ("#fbd9b3", "#d97706")   # log attrs (orange)
GREY  = ("#e4e7eb", "#9aa5b1")

INK    = "#1f2933"
SUB    = "#52606d"
EDGE   = "#3e4c59"

# Arrow / line colors per family of conversion.
COL_UNMARSHAL = "#3f7ad6"   # blue family — proto unmarshal/marshal
COL_ZEROCOPY  = "#5fa572"   # green family — Arrow zero-copy view
COL_TRANSPOSE = "#a8261b"   # red family — direct OTLP->records transpose
COL_RENDER    = "#7d4fa0"   # purple family — records -> OTLP encode

# --------------------------------------------------------------- geometry
COL_X      = (300, 960, 1620)   # column centers
MIDDLE_Y   = 535                # center of the pass-through frame

BYTE_W     = 18
BYTE_H     = 28
N_BYTES    = 16

# Byte patterns (section keys per byte).
PAT_OTLP = ["res","res","sco","sco","log","log","log","attr","attr",
            "res","res","sco","log","log","attr","attr"]
PAT_OTAP = ["res","res","res","res","sco","sco","sco","log","log","log","log",
            "attr","attr","attr","attr","attr"]
SECTION_FILL = {"res": RES, "sco": SCOPE, "log": LOG, "attr": ATTR}

# Middle objects box.
OBJ_X, OBJ_Y, OBJ_W, OBJ_H = 800, 130, 320, 240

# Same wire bytes in memory, padded on all sides.
PASS_W, PASS_H = BYTE_W * len(PAT_OTLP) + 32, BYTE_H + 48
PASS_X, PASS_Y = COL_X[1] - PASS_W / 2, MIDDLE_Y - PASS_H / 2

# Middle record batches frame.
RB_X, RB_Y, RB_W, RB_H = 760, 690, 400, 260

ROW_SPACING = RB_Y + RB_H / 2 - MIDDLE_Y
OTLP_IO_Y = MIDDLE_Y - ROW_SPACING / 3
OTAP_IO_Y = OTLP_IO_Y + ROW_SPACING


# --------------------------------------------------------------- helpers
def text(x, y, s, *, size=18, weight=400, anchor="start", fill=INK,
         family="Inter, 'Helvetica Neue', Arial, sans-serif"):
    """Single-line text. For multi-line, use multiline_text()."""
    return (f'<text x="{x:.1f}" y="{y:.1f}" font-size="{size}" '
            f'font-weight="{weight}" text-anchor="{anchor}" '
            f'fill="{fill}" font-family="{family}">{s}</text>')


def multiline_text(x, y, lines, *, size=15, weight=700, anchor="middle",
                   fill=INK, line_height=1.15):
    """Render `lines` (list[str]) centered around (x, y)."""
    n = len(lines)
    dy = size * line_height
    # Top baseline so the block is vertically centered on y.
    y0 = y - dy * (n - 1) / 2
    out = [(f'<text x="{x:.1f}" y="{y0:.1f}" font-size="{size}" '
            f'font-weight="{weight}" text-anchor="{anchor}" fill="{fill}" '
            f'font-family="Inter, \'Helvetica Neue\', Arial, sans-serif">')]
    for i, line in enumerate(lines):
        if i == 0:
            out.append(f'<tspan x="{x:.1f}">{line}</tspan>')
        else:
            out.append(f'<tspan x="{x:.1f}" dy="{dy:.1f}">{line}</tspan>')
    out.append("</text>")
    return "".join(out)


def rect(x, y, w, h, fill, stroke, *, sw=1.2, rx=3):
    return (f'<rect x="{x:.1f}" y="{y:.1f}" width="{w:.1f}" height="{h:.1f}" '
            f'rx="{rx}" ry="{rx}" fill="{fill}" stroke="{stroke}" '
            f'stroke-width="{sw}"/>')


def byte_strip(cx, cy, pattern, *, label=None):
    """Draw a horizontal row of byte cells centered on (cx, cy)."""
    parts = []
    n = len(pattern)
    total_w = n * BYTE_W
    x0 = cx - total_w / 2
    y0 = cy - BYTE_H / 2
    for i, key in enumerate(pattern):
        fill, stroke = SECTION_FILL[key]
        parts.append(rect(x0 + i * BYTE_W, y0, BYTE_W, BYTE_H,
                          fill, stroke, sw=0.9, rx=2))
    if label:
        parts.append(text(cx, y0 - 14, label, size=24, weight=700,
                          anchor="middle"))
    bbox = (x0, y0, total_w, BYTE_H)
    return parts, bbox


def _box(cx, cy, key, *, w=28, h=22):
    fill, stroke = SECTION_FILL[key]
    return rect(cx - w / 2, cy - h / 2, w, h, fill, stroke, sw=1.2, rx=4)


def _ptr(x1, y1, x2, y2):
    """Thin pointer arrow used inside the abstract object diagram."""
    return (f'<line x1="{x1:.1f}" y1="{y1:.1f}" '
            f'x2="{x2:.1f}" y2="{y2:.1f}" stroke="{EDGE}" '
            f'stroke-width="1.4" marker-end="url(#head-{EDGE[1:]})"/>')


def message_objects():
    """Tiny, abstract box-and-pointer figure: just colored boxes wired up.

    Hierarchy:
        resource (green)
          -> scope (purple)
              -> three records (blue), each pointing to attrs (orange)
    """
    parts = []
    # Frame around the abstract figure (light, like the other middle frame).
    parts.append(rect(OBJ_X, OBJ_Y, OBJ_W, OBJ_H, "#fafbfc", EDGE,
                      sw=1.6, rx=10))
    parts.append(text(OBJ_X + OBJ_W / 2, OBJ_Y - 14,
                      "message objects",
                      size=24, weight=700, anchor="middle", fill=INK))

    cx = OBJ_X + OBJ_W / 2

    # Resource (green) at top.
    res_y = OBJ_Y + 30
    parts.append(_box(cx, res_y, "res"))

    # Scope (purple) below.
    sco_y = res_y + 50
    parts.append(_box(cx, sco_y, "sco"))
    parts.append(_ptr(cx, res_y + 11, cx, sco_y - 11))

    # Three records (blue) branching, each with attrs (orange) child.
    rec_y = sco_y + 60
    rec_xs = [cx - 80, cx, cx + 80]
    attr_y = rec_y + 50
    for rx in rec_xs:
        parts.append(_box(rx, rec_y, "log"))
        parts.append(_ptr(cx, sco_y + 11, rx, rec_y - 11))
        parts.append(_box(rx, attr_y, "attr"))
        parts.append(_ptr(rx, rec_y + 11, rx, attr_y - 11))

    return parts


def record_batches():
    """Four Arrow record batches, each made of multiple vertical column-arrays
    sitting side-by-side. Each individual stack is one Arrow array."""
    parts = []
    parts.append(rect(RB_X, RB_Y, RB_W, RB_H, "#fafbfc", EDGE,
                      sw=1.6, rx=10))
    parts.append(text(RB_X + RB_W / 2, RB_Y - 14,
                      "record batches",
                      size=24, weight=700, anchor="middle", fill=INK))

    # (key, n_columns, n_cells)
    batches = [
        ("res",  2, 5),
        ("sco",  2, 4),
        ("log",  3, 6),
        ("attr", 2, 7),
    ]
    cell_w = 18
    cell_h = 18
    intra_gap = 3   # gap between columns within a batch

    # Compute total width used by the batches; distribute the remaining
    # space as equal gaps between batches (and a half-gap on each end).
    block_widths = [n_cols * cell_w + (n_cols - 1) * intra_gap
                    for _, n_cols, _ in batches]
    inner_w = RB_W - 28          # 14px padding on each side of the frame
    free = inner_w - sum(block_widths)
    inter_gap = free / len(batches)   # one gap between batches plus margins

    cur_x = RB_X + 14 + inter_gap / 2
    top_y = RB_Y + 38

    for (key, n_cols, n_cells), block_w in zip(batches, block_widths):
        fill, stroke = SECTION_FILL[key]
        for c in range(n_cols):
            x = cur_x + c * (cell_w + intra_gap)
            for j in range(n_cells):
                y = top_y + j * cell_h
                parts.append(rect(x, y, cell_w, cell_h, fill, stroke,
                                  sw=0.7, rx=2))
        cur_x += block_w + inter_gap
    return parts


def arrow(x1, y1, x2, y2, label, *, label_offset=(0, -38)):
    bend = (x2 - x1) * 0.4
    d = (f'M {x1:.1f},{y1:.1f} C {x1 + bend:.1f},{y1:.1f} '
         f'{x2 - bend:.1f},{y2:.1f} {x2:.1f},{y2:.1f}')
    out = [(f'<path d="{d}" fill="none" stroke="{EDGE}" stroke-linecap="round" '
            f'stroke-width="2.2" marker-end="url(#head-{EDGE[1:]})"/>')]
    lx = (x1 + x2) / 2 + label_offset[0]
    ly = (y1 + y2) / 2 + label_offset[1]
    out.append(multiline_text(lx, ly, label.splitlines(), size=22))
    return out


# --------------------------------------------------------------- render
def render() -> str:
    parts: list[str] = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {W} {H}" '
        f'width="{W}" height="{H}" '
        f'font-family="Inter, \'Helvetica Neue\', Arial, sans-serif">'
    )
    parts.append(f'<rect width="{W}" height="{H}" fill="#ffffff"/>')

    # Arrowhead markers, one per stroke color.
    parts.append("<defs>")
    cid = EDGE[1:]
    parts.append(
        f'<marker id="head-{cid}" viewBox="0 0 10 10" refX="9" refY="5" '
        f'markerWidth="6" markerHeight="6" orient="auto-start-reverse">'
        f'<path d="M 0 0 L 10 5 L 0 10 z" fill="{EDGE}"/></marker>'
    )
    parts.append("</defs>")

    # (Slide deck supplies the title; intentionally none here.)

    # Left column byte strips.
    p, bbox_L_otlp = byte_strip(COL_X[0], OTLP_IO_Y, PAT_OTLP,
                                label="OTLP bytes")
    parts.extend(p)
    p, bbox_L_otap = byte_strip(COL_X[0], OTAP_IO_Y, PAT_OTAP,
                                label="OTAP bytes")
    parts.extend(p)

    # Right column byte strips.
    p, bbox_R_otlp = byte_strip(COL_X[2], OTLP_IO_Y, PAT_OTLP,
                                label="OTLP bytes")
    parts.extend(p)
    p, bbox_R_otap = byte_strip(COL_X[2], OTAP_IO_Y, PAT_OTAP,
                                label="OTAP bytes")
    parts.extend(p)

    parts.extend(message_objects())
    parts.append(rect(PASS_X, PASS_Y, PASS_W, PASS_H, "#fafbfc", EDGE,
                      sw=1.6, rx=10))
    parts.append(text(COL_X[1], PASS_Y - 14, "pass through",
                      size=24, weight=700, anchor="middle"))
    p, _ = byte_strip(COL_X[1], MIDDLE_Y, PAT_OTLP)
    parts.extend(p)
    parts.extend(record_batches())

    # ----- arrows -----
    # Anchor points on byte strips (right edge / left edge midline).
    L_otlp_right = (bbox_L_otlp[0] + bbox_L_otlp[2] + 4,
                    bbox_L_otlp[1] + bbox_L_otlp[3] / 2)
    L_otap_right = (bbox_L_otap[0] + bbox_L_otap[2] + 4,
                    bbox_L_otap[1] + bbox_L_otap[3] / 2)
    R_otlp_left  = (bbox_R_otlp[0] - 4,
                    bbox_R_otlp[1] + bbox_R_otlp[3] / 2)
    R_otap_left  = (bbox_R_otap[0] - 4,
                    bbox_R_otap[1] + bbox_R_otap[3] / 2)

    obj_left   = (OBJ_X - 4, OBJ_Y + OBJ_H / 2)
    obj_right  = (OBJ_X + OBJ_W + 4, OBJ_Y + OBJ_H / 2)
    rb_left    = (RB_X - 4, RB_Y + RB_H / 2)
    rb_right   = (RB_X + RB_W + 4, RB_Y + RB_H / 2)
    parts.extend(arrow(L_otlp_right[0], OTLP_IO_Y - 10, *obj_left,
                       "unmarshal", label_offset=(-53, -45)))
    parts.extend(arrow(*obj_right, R_otlp_left[0], OTLP_IO_Y - 10,
                       "marshal", label_offset=(53, -45)))

    parts.extend(arrow(*L_otlp_right, PASS_X - 4, MIDDLE_Y, "zero copy"))
    parts.extend(arrow(PASS_X + PASS_W + 4, MIDDLE_Y, *R_otlp_left, "zero copy"))

    parts.extend(arrow(L_otlp_right[0], OTLP_IO_Y + 10,
                       rb_left[0], rb_left[1] - 30, "transpose\nunmarshal",
                       label_offset=(-60, 62)))
    parts.extend(arrow(rb_right[0], rb_right[1] - 30,
                       R_otlp_left[0], OTLP_IO_Y + 10, "transpose\nmarshal",
                       label_offset=(60, 62)))

    parts.extend(arrow(*L_otap_right, *rb_left, "zero copy", label_offset=(0, 60)))
    parts.extend(arrow(*rb_right, *R_otap_left, "zero copy", label_offset=(0, 60)))

    parts.append("</svg>")
    return "\n".join(parts)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT)
    args = ap.parse_args()
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(render())
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
