//! Anti-aliased shape primitives: rounded rectangles with per-corner radii,
//! pills, circles, 1-pixel borders, one soft shadow, and convex polygons.
//!
//! A [`Shape`] is a pure-Rust descriptor. [`Batch::push_shape`](crate::batch::Batch::push_shape)
//! turns it into [`ShapeVertex`] data under [`Material::Shape`](crate::batch::Material::Shape).
//! Every rounded shape is a single padded quad: the fragment shader in
//! [`glsl`] evaluates a signed distance field, so a widget costs four vertices
//! and six indices no matter how many corners, borders or radii it has.
//! Consecutive shapes with the same clip merge into one [`DrawCmd`](crate::batch::DrawCmd).
//!
//! The functions in this module ([`sd_round_box`], [`coverage`], [`shade_round_rect`])
//! are the CPU twin of the shader. Tests pin the maths here and the Chromium
//! pixel test pins that the GPU agrees with it.
//!
//! Coordinates are in the same pixel space as [`Quad`](crate::batch::Quad).
//! A caller drawing at device pixel ratio 2 passes already-scaled geometry,
//! so a "1 pixel border" is `Border::new(1.0 * scale, color)`.

use crate::types::{Color, Rect, Vec2};

/// Width in pixels of the anti-aliasing fringe added around every shape quad.
pub const AA_FRINGE: f32 = 1.0;

/// Floats per [`ShapeVertex`] when packed for the GPU.
pub const SHAPE_FLOATS: usize = 21;

/// Vertex attribute layout of a packed [`ShapeVertex`]: name and component
/// count, in order. The renderer and the pixel-test harness both read this
/// table, so they cannot drift from [`ShapeVertex::write_floats`].
pub const SHAPE_ATTRIBS: [(&str, usize); 7] = [
    ("a_pos", 2),
    ("a_local", 2),
    ("a_color", 4),
    ("a_border", 4),
    ("a_params", 4),
    ("a_radii", 4),
    ("a_kind", 1),
];

/// Selects the fragment shader branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ShapeKind {
    /// Rounded rectangle with optional border (pills and circles included).
    RoundRect = 0,
    /// Soft box shadow.
    Shadow = 1,
    /// Flat per-vertex colour with interpolated alpha (polygon fans and feathers).
    Fan = 2,
}

/// One vertex of a shape quad or polygon.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapeVertex {
    /// Pixel position.
    pub pos: Vec2,
    /// Position relative to the shape centre, in pixels.
    pub local: Vec2,
    /// Fill colour (shadow colour for shadows).
    pub color: Color,
    /// Border colour.
    pub border_color: Color,
    /// `[half_width, half_height, border_width, shadow_blur]`.
    pub params: [f32; 4],
    /// Corner radii `[top_left, top_right, bottom_right, bottom_left]`.
    pub radii: [f32; 4],
    /// Shader branch.
    pub kind: ShapeKind,
}

impl ShapeVertex {
    /// Append the vertex as [`SHAPE_FLOATS`] floats in [`SHAPE_ATTRIBS`] order.
    pub fn write_floats(&self, out: &mut Vec<f32>) {
        out.extend_from_slice(&[self.pos.x, self.pos.y, self.local.x, self.local.y]);
        out.extend_from_slice(&[self.color.r, self.color.g, self.color.b, self.color.a]);
        out.extend_from_slice(&[
            self.border_color.r,
            self.border_color.g,
            self.border_color.b,
            self.border_color.a,
        ]);
        out.extend_from_slice(&self.params);
        out.extend_from_slice(&self.radii);
        out.push(self.kind as u8 as f32);
    }
}

/// Per-corner radii in pixels: top-left, top-right, bottom-right, bottom-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CornerRadii {
    pub tl: f32,
    pub tr: f32,
    pub br: f32,
    pub bl: f32,
}

impl CornerRadii {
    pub const ZERO: CornerRadii = CornerRadii {
        tl: 0.0,
        tr: 0.0,
        br: 0.0,
        bl: 0.0,
    };

    pub fn uniform(r: f32) -> Self {
        Self {
            tl: r,
            tr: r,
            br: r,
            bl: r,
        }
    }

    pub fn new(tl: f32, tr: f32, br: f32, bl: f32) -> Self {
        Self { tl, tr, br, bl }
    }

    /// Negative radii become zero. Radii that do not fit are scaled down
    /// together so that adjacent corners never overlap (the CSS rule).
    pub fn clamped_to(self, w: f32, h: f32) -> [f32; 4] {
        let r = [
            self.tl.max(0.0),
            self.tr.max(0.0),
            self.br.max(0.0),
            self.bl.max(0.0),
        ];
        let mut f = 1.0_f32;
        for (sum, len) in [
            (r[0] + r[1], w),
            (r[3] + r[2], w),
            (r[0] + r[3], h),
            (r[1] + r[2], h),
        ] {
            if sum > len && sum > 0.0 {
                f = f.min(len / sum);
            }
        }
        [r[0] * f, r[1] * f, r[2] * f, r[3] * f]
    }
}

/// An inside border of `width` pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Border {
    pub width: f32,
    pub color: Color,
}

impl Border {
    pub fn new(width: f32, color: Color) -> Self {
        Self { width, color }
    }
}

/// Why a polygon was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolygonError {
    /// Fewer than three points.
    TooFewPoints,
    /// Zero area.
    Degenerate,
    /// Edges cross, touch, or fold back on each other.
    SelfIntersecting,
}

/// A validated simple polygon (convex or concave).
#[derive(Clone, Debug, PartialEq)]
pub struct Polygon {
    points: Vec<Vec2>,
    convex: bool,
}

impl Polygon {
    /// A simple polygon (concave allowed) in either winding order. Collinear
    /// points are allowed. Self-intersecting, self-touching, zero-area and
    /// repeated-point outlines are refused.
    pub fn new(points: Vec<Vec2>) -> Result<Self, PolygonError> {
        if points.len() < 3 {
            return Err(PolygonError::TooFewPoints);
        }
        let n = points.len();
        for i in 0..n {
            let (a, b) = (points[i], points[(i + 1) % n]);
            if (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9 {
                return Err(PolygonError::Degenerate);
            }
        }
        // All points on one line.
        let (p0, p1) = (points[0], points[1]);
        if points
            .iter()
            .all(|q| ((p1.x - p0.x) * (q.y - p0.y) - (p1.y - p0.y) * (q.x - p0.x)).abs() < 1e-6)
        {
            return Err(PolygonError::Degenerate);
        }
        // Adjacent edges must not fold back onto each other.
        for i in 0..n {
            let (a, b, c) = (points[i], points[(i + 1) % n], points[(i + 2) % n]);
            let cross = (b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x);
            let dot = (b.x - a.x) * (c.x - b.x) + (b.y - a.y) * (c.y - b.y);
            if cross.abs() < 1e-6 && dot < 0.0 {
                return Err(PolygonError::SelfIntersecting);
            }
        }
        // Non-adjacent edges must not meet at all.
        for i in 0..n {
            for j in i + 2..n {
                if i == 0 && j == n - 1 {
                    continue;
                }
                if segments_meet(
                    points[i],
                    points[(i + 1) % n],
                    points[j],
                    points[(j + 1) % n],
                ) {
                    return Err(PolygonError::SelfIntersecting);
                }
            }
        }
        if signed_area(&points).abs() < 1e-6 {
            return Err(PolygonError::Degenerate);
        }
        let orient = signed_area(&points).signum();
        let convex = (0..n).all(|i| {
            let (a, b, c) = (points[i], points[(i + 1) % n], points[(i + 2) % n]);
            ((b.x - a.x) * (c.y - b.y) - (b.y - a.y) * (c.x - b.x)) * orient >= -1e-6
        });
        Ok(Self { points, convex })
    }

    pub fn is_convex(&self) -> bool {
        self.convex
    }

    /// Triangles (as point indices) that exactly tile the polygon. A convex
    /// polygon is a fan. A concave one is ear-clipped. The diagonals are
    /// internal: only the polygon outline gets an anti-aliasing feather.
    pub fn triangulate(&self) -> Vec<[usize; 3]> {
        let p = &self.points;
        let n = p.len();
        if self.convex {
            return (1..n - 1).map(|i| [0, i, i + 1]).collect();
        }
        let orient = signed_area(p).signum();
        let cross =
            |a: Vec2, b: Vec2, c: Vec2| (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
        let mut rem: Vec<usize> = (0..n).collect();
        let mut tris = Vec::with_capacity(n - 2);
        while rem.len() > 3 {
            let m = rem.len();
            let mut found = None;
            for k in 0..m {
                let (ia, ib, ic) = (rem[(k + m - 1) % m], rem[k], rem[(k + 1) % m]);
                let (a, b, c) = (p[ia], p[ib], p[ic]);
                if cross(a, b, c) * orient <= 1e-6 {
                    continue;
                }
                let blocked = rem.iter().any(|&q| {
                    if q == ia || q == ib || q == ic {
                        return false;
                    }
                    let d = p[q];
                    cross(a, b, d) * orient >= -1e-6
                        && cross(b, c, d) * orient >= -1e-6
                        && cross(c, a, d) * orient >= -1e-6
                });
                if !blocked {
                    found = Some((k, [ia, ib, ic]));
                    break;
                }
            }
            match found {
                Some((k, t)) => {
                    tris.push(t);
                    rem.remove(k);
                }
                None => {
                    // Only collinear leftovers: drop one without a triangle.
                    let k = (0..m).find(|&k| {
                        let (a, b, c) = (p[rem[(k + m - 1) % m]], p[rem[k]], p[rem[(k + 1) % m]]);
                        cross(a, b, c).abs() <= 1e-6
                    });
                    match k {
                        Some(k) => {
                            rem.remove(k);
                        }
                        None => break,
                    }
                }
            }
        }
        if rem.len() == 3 {
            let (a, b, c) = (p[rem[0]], p[rem[1]], p[rem[2]]);
            if cross(a, b, c).abs() > 1e-6 {
                tris.push([rem[0], rem[1], rem[2]]);
            }
        }
        tris
    }

    pub fn points(&self) -> &[Vec2] {
        &self.points
    }

    pub fn area(&self) -> f32 {
        signed_area(&self.points).abs()
    }
}

fn segments_meet(a: Vec2, b: Vec2, c: Vec2, d: Vec2) -> bool {
    let o = |p: Vec2, q: Vec2, r: Vec2| (q.x - p.x) * (r.y - p.y) - (q.y - p.y) * (r.x - p.x);
    let on = |p: Vec2, q: Vec2, r: Vec2| {
        r.x >= p.x.min(q.x) - 1e-6
            && r.x <= p.x.max(q.x) + 1e-6
            && r.y >= p.y.min(q.y) - 1e-6
            && r.y <= p.y.max(q.y) + 1e-6
    };
    let (o1, o2, o3, o4) = (o(a, b, c), o(a, b, d), o(c, d, a), o(c, d, b));
    if o1 * o2 < 0.0 && o3 * o4 < 0.0 {
        return true;
    }
    (o1.abs() < 1e-6 && on(a, b, c))
        || (o2.abs() < 1e-6 && on(a, b, d))
        || (o3.abs() < 1e-6 && on(c, d, a))
        || (o4.abs() < 1e-6 && on(c, d, b))
}

fn signed_area(p: &[Vec2]) -> f32 {
    let n = p.len();
    let mut a = 0.0;
    for i in 0..n {
        let j = (i + 1) % n;
        a += p[i].x * p[j].y - p[j].x * p[i].y;
    }
    a * 0.5
}

/// A shape request. Build one with the constructors, then pass it to
/// [`Batch::push_shape`](crate::batch::Batch::push_shape).
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    /// Rounded rectangle. A pill and a circle are rounded rectangles whose
    /// radii are half the short side.
    RoundRect {
        rect: Rect,
        radii: CornerRadii,
        fill: Color,
        border: Option<Border>,
    },
    /// Soft shadow of a rounded rectangle. `blur` is the half width of the
    /// falloff in pixels: coverage is 0.5 on the (offset) edge, 1 at `blur`
    /// inside it and 0 at `blur` outside it.
    Shadow {
        rect: Rect,
        radii: CornerRadii,
        offset: Vec2,
        blur: f32,
        color: Color,
    },
    /// Simple polygon (concave allowed) with a one-pixel anti-aliased edge.
    Polygon { polygon: Polygon, fill: Color },
}

impl Shape {
    pub fn rounded_rect(rect: Rect, radii: CornerRadii, fill: Color) -> Self {
        Shape::RoundRect {
            rect,
            radii,
            fill,
            border: None,
        }
    }

    /// Fully round ends: radius is half the short side.
    pub fn pill(rect: Rect, fill: Color) -> Self {
        Self::rounded_rect(rect, CornerRadii::uniform(rect.w.min(rect.h) * 0.5), fill)
    }

    pub fn circle(center: Vec2, radius: f32, fill: Color) -> Self {
        let rect = Rect::new(
            center.x - radius,
            center.y - radius,
            radius * 2.0,
            radius * 2.0,
        );
        Self::rounded_rect(rect, CornerRadii::uniform(radius), fill)
    }

    pub fn shadow(rect: Rect, radii: CornerRadii, offset: Vec2, blur: f32, color: Color) -> Self {
        Shape::Shadow {
            rect,
            radii,
            offset,
            blur,
            color,
        }
    }

    pub fn polygon(points: Vec<Vec2>, fill: Color) -> Result<Self, PolygonError> {
        Ok(Shape::Polygon {
            polygon: Polygon::new(points)?,
            fill,
        })
    }

    /// A right-pointing chevron end: flat left edge, point on the right
    /// `depth` pixels deep. Convex, so it is one fan.
    pub fn chevron_right(rect: Rect, depth: f32, fill: Color) -> Result<Self, PolygonError> {
        let d = depth.clamp(0.0, rect.w);
        Self::polygon(
            vec![
                Vec2::new(rect.x, rect.y),
                Vec2::new(rect.x + rect.w - d, rect.y),
                Vec2::new(rect.x + rect.w, rect.y + rect.h * 0.5),
                Vec2::new(rect.x + rect.w - d, rect.y + rect.h),
                Vec2::new(rect.x, rect.y + rect.h),
            ],
            fill,
        )
    }

    /// Add an inside border. Only rounded rectangles have one; other shapes are returned unchanged.
    pub fn with_border(mut self, width: f32, color: Color) -> Self {
        if let Shape::RoundRect { border, .. } = &mut self {
            *border = Some(Border::new(width, color));
        }
        self
    }

    /// Build the vertices and indices. Indices are relative to the returned vertices.
    pub(crate) fn tessellate(&self) -> (Vec<ShapeVertex>, Vec<u32>) {
        match self {
            Shape::RoundRect {
                rect,
                radii,
                fill,
                border,
            } => {
                if !(rect.w > 0.0 && rect.h > 0.0) {
                    return (Vec::new(), Vec::new());
                }
                let half = [rect.w * 0.5, rect.h * 0.5];
                let bw = border
                    .map(|b| b.width.clamp(0.0, half[0].min(half[1])))
                    .unwrap_or(0.0);
                let bc = border.map(|b| b.color).unwrap_or_default();
                round_quad(
                    *rect,
                    AA_FRINGE,
                    radii.clamped_to(rect.w, rect.h),
                    *fill,
                    bc,
                    [half[0], half[1], bw, 0.0],
                    ShapeKind::RoundRect,
                    Vec2::default(),
                )
            }
            Shape::Shadow {
                rect,
                radii,
                offset,
                blur,
                color,
            } => {
                if !(rect.w > 0.0 && rect.h > 0.0) {
                    return (Vec::new(), Vec::new());
                }
                let blur = blur.max(0.0);
                round_quad(
                    *rect,
                    blur + AA_FRINGE,
                    radii.clamped_to(rect.w, rect.h),
                    *color,
                    Color::default(),
                    [rect.w * 0.5, rect.h * 0.5, 0.0, blur.max(1e-3)],
                    ShapeKind::Shadow,
                    *offset,
                )
            }
            Shape::Polygon { polygon, fill } => tessellate_polygon(polygon, *fill),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn round_quad(
    rect: Rect,
    pad: f32,
    radii: [f32; 4],
    color: Color,
    border_color: Color,
    params: [f32; 4],
    kind: ShapeKind,
    offset: Vec2,
) -> (Vec<ShapeVertex>, Vec<u32>) {
    let c = rect.center();
    let cx = c.x + offset.x;
    let cy = c.y + offset.y;
    let hx = rect.w * 0.5 + pad;
    let hy = rect.h * 0.5 + pad;
    let corner = |sx: f32, sy: f32| ShapeVertex {
        pos: Vec2::new(cx + sx * hx, cy + sy * hy),
        local: Vec2::new(sx * hx, sy * hy),
        color,
        border_color,
        params,
        radii,
        kind,
    };
    (
        vec![
            corner(-1.0, -1.0),
            corner(1.0, -1.0),
            corner(1.0, 1.0),
            corner(-1.0, 1.0),
        ],
        vec![0, 1, 2, 0, 2, 3],
    )
}

/// Inner fan at full alpha plus a one-pixel feather ring fading to zero alpha,
/// centred on the outline (half a pixel inside, half outside).
fn tessellate_polygon(polygon: &Polygon, fill: Color) -> (Vec<ShapeVertex>, Vec<u32>) {
    let p = polygon.points();
    let n = p.len();
    // Outward normals depend on winding.
    let orient = signed_area(p).signum();
    let edge_normal = |i: usize| {
        let a = p[i];
        let b = p[(i + 1) % n];
        let (dx, dy) = (b.x - a.x, b.y - a.y);
        let len = (dx * dx + dy * dy).sqrt().max(1e-9);
        // For y-down screen space with positive signed area (clockwise on screen),
        // the outward normal of edge (dx,dy) is (dy,-dx).
        Vec2::new(dy / len * orient, -dx / len * orient)
    };
    let mut verts = Vec::with_capacity(2 * n);
    let mk = |pos: Vec2, a: f32| ShapeVertex {
        pos,
        local: Vec2::default(),
        color: Color::rgba(fill.r, fill.g, fill.b, fill.a * a),
        border_color: Color::default(),
        params: [0.0; 4],
        radii: [0.0; 4],
        kind: ShapeKind::Fan,
    };
    let half = AA_FRINGE * 0.5;
    let mut offs = Vec::with_capacity(n);
    for i in 0..n {
        let n0 = edge_normal((i + n - 1) % n);
        let n1 = edge_normal(i);
        let (mx, my) = (n0.x + n1.x, n0.y + n1.y);
        let ml = (mx * mx + my * my).sqrt();
        let (nx, ny) = if ml < 1e-6 {
            (n1.x, n1.y)
        } else {
            (mx / ml, my / ml)
        };
        // Miter: keep the ring one pixel wide perpendicular to each edge, capped for sharp tips.
        let cos_half = (nx * n1.x + ny * n1.y).max(0.5);
        offs.push(Vec2::new(nx / cos_half * half, ny / cos_half * half));
    }
    for i in 0..n {
        verts.push(mk(Vec2::new(p[i].x - offs[i].x, p[i].y - offs[i].y), 1.0));
    }
    for i in 0..n {
        verts.push(mk(Vec2::new(p[i].x + offs[i].x, p[i].y + offs[i].y), 0.0));
    }
    let mut idx = Vec::with_capacity(3 * (n - 2) + 6 * n);
    for t in polygon.triangulate() {
        idx.extend_from_slice(&[t[0] as u32, t[1] as u32, t[2] as u32]);
    }
    // Feather only along the outline, never along triangulation diagonals.
    for i in 0..n {
        let j = (i + 1) % n;
        let (ii, ij, oi, oj) = (i as u32, j as u32, (n + i) as u32, (n + j) as u32);
        idx.extend_from_slice(&[ii, ij, oj, ii, oj, oi]);
    }
    (verts, idx)
}

// ---------------------------------------------------------------------------
// CPU twin of the fragment shader.
// ---------------------------------------------------------------------------

/// Signed distance from `p` (relative to the centre, y down) to a rounded box
/// with half extents `half` and radii `[tl, tr, br, bl]`. Negative inside.
pub fn sd_round_box(p: Vec2, half: Vec2, radii: [f32; 4]) -> f32 {
    let r = if p.x < 0.0 {
        if p.y < 0.0 {
            radii[0]
        } else {
            radii[3]
        }
    } else if p.y < 0.0 {
        radii[1]
    } else {
        radii[2]
    };
    let qx = p.x.abs() - half.x + r;
    let qy = p.y.abs() - half.y + r;
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    qx.max(qy).min(0.0) + outside - r
}

/// Signed distance from `p` to a simple polygon, negative inside. CPU twin
/// for the polygon feather: its coverage is `coverage(sd_polygon(..), 1.0)`.
pub fn sd_polygon(poly: &Polygon, p: Vec2) -> f32 {
    let pts = poly.points();
    let n = pts.len();
    let mut best = f32::MAX;
    let mut inside = false;
    for i in 0..n {
        let (a, b) = (pts[i], pts[(i + 1) % n]);
        let (ex, ey) = (b.x - a.x, b.y - a.y);
        let t = (((p.x - a.x) * ex + (p.y - a.y) * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        let (dx, dy) = (p.x - (a.x + t * ex), p.y - (a.y + t * ey));
        best = best.min((dx * dx + dy * dy).sqrt());
        if (a.y > p.y) != (b.y > p.y) && p.x < a.x + (p.y - a.y) / (b.y - a.y) * ex {
            inside = !inside;
        }
    }
    if inside {
        -best
    } else {
        best
    }
}

/// Pixel coverage for signed distance `d` when one pixel spans `px` distance
/// units. Linear one-pixel ramp centred on the edge: 0.5 at `d = 0`.
pub fn coverage(d: f32, px: f32) -> f32 {
    (0.5 - d / px.max(1e-3)).clamp(0.0, 1.0)
}

/// Shader-equivalent colour (non-premultiplied) of a rounded rectangle at
/// `local`. `px` is the pixel size in distance units (1.0 when geometry is in
/// device pixels).
pub fn shade_round_rect(
    local: Vec2,
    half: Vec2,
    radii: [f32; 4],
    border_width: f32,
    fill: Color,
    border: Color,
    px: f32,
) -> Color {
    let d = sd_round_box(local, half, radii);
    let ao = coverage(d, px);
    let ai = if border_width > 0.0 {
        coverage(d + border_width, px)
    } else {
        ao
    };
    let fa = fill.a * ai;
    let ba = if border_width > 0.0 {
        border.a * (ao - ai).max(0.0)
    } else {
        0.0
    };
    let a = fa + ba;
    if a <= 0.0 {
        return Color::rgba(0.0, 0.0, 0.0, 0.0);
    }
    Color::rgba(
        (fill.r * fa + border.r * ba) / a,
        (fill.g * fa + border.g * ba) / a,
        (fill.b * fa + border.b * ba) / a,
        a,
    )
}

/// Shader-equivalent alpha multiplier of a shadow at `local`.
pub fn shadow_alpha(local: Vec2, half: Vec2, radii: [f32; 4], blur: f32) -> f32 {
    let d = sd_round_box(local, half, radii);
    let t = ((d + blur) / (2.0 * blur)).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

/// GLSL ES 3.00 sources for the shape program. Shared by the WebGL2 renderer
/// and the Chromium pixel test so both run the same text.
pub mod glsl {
    pub const VERT: &str = r#"#version 300 es
in vec2 a_pos;
in vec2 a_local;
in vec4 a_color;
in vec4 a_border;
in vec4 a_params;
in vec4 a_radii;
in float a_kind;
uniform vec2 u_resolution;
out vec2 v_local;
out vec4 v_color;
flat out vec4 v_border;
flat out vec4 v_params;
flat out vec4 v_radii;
flat out float v_kind;
void main() {
  vec2 clip = (a_pos / u_resolution) * 2.0 - 1.0;
  gl_Position = vec4(clip.x, -clip.y, 0.0, 1.0);
  v_local = a_local;
  v_color = a_color;
  v_border = a_border;
  v_params = a_params;
  v_radii = a_radii;
  v_kind = a_kind;
}
"#;

    pub const FRAG: &str = r#"#version 300 es
precision highp float;
in vec2 v_local;
in vec4 v_color;
flat in vec4 v_border;
flat in vec4 v_params;
flat in vec4 v_radii;
flat in float v_kind;
out vec4 fragColor;

float sd_round_box(vec2 p, vec2 h, vec4 r) {
  float rad = p.x < 0.0 ? (p.y < 0.0 ? r.x : r.w) : (p.y < 0.0 ? r.y : r.z);
  vec2 q = abs(p) - h + rad;
  return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - rad;
}

float coverage(float d, float px) {
  return clamp(0.5 - d / max(px, 0.001), 0.0, 1.0);
}

void main() {
  if (v_kind > 1.5) {
    fragColor = v_color;
    return;
  }
  float d = sd_round_box(v_local, v_params.xy, v_radii);
  if (v_kind > 0.5) {
    float blur = v_params.w;
    float t = clamp((d + blur) / (2.0 * blur), 0.0, 1.0);
    float a = 1.0 - t * t * (3.0 - 2.0 * t);
    fragColor = vec4(v_color.rgb, v_color.a * a);
    return;
  }
  float px = length(vec2(dFdx(d), dFdy(d)));
  float bw = v_params.z;
  float ao = coverage(d, px);
  float ai = bw > 0.0 ? coverage(d + bw, px) : ao;
  float fa = v_color.a * ai;
  float ba = bw > 0.0 ? v_border.a * max(ao - ai, 0.0) : 0.0;
  float a = fa + ba;
  if (a <= 0.0) {
    fragColor = vec4(0.0);
    return;
  }
  fragColor = vec4((v_color.rgb * fa + v_border.rgb * ba) / a, a);
}
"#;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(r: f32, g: f32, b: f32, a: f32) -> Color {
        Color::rgba(r, g, b, a)
    }

    #[test]
    fn sd_matches_plain_box_with_zero_radius() {
        let h = Vec2::new(10.0, 5.0);
        let z = [0.0; 4];
        assert_eq!(sd_round_box(Vec2::new(0.0, 0.0), h, z), -5.0);
        assert_eq!(sd_round_box(Vec2::new(10.0, 0.0), h, z), 0.0);
        assert_eq!(sd_round_box(Vec2::new(13.0, 0.0), h, z), 3.0);
        // Diagonal outside a sharp corner is the euclidean distance.
        let d = sd_round_box(Vec2::new(13.0, 9.0), h, z);
        assert!((d - 5.0).abs() < 1e-5, "{d}");
    }

    #[test]
    fn sd_uses_the_radius_of_each_corner() {
        let h = Vec2::new(20.0, 20.0);
        // Only the top-left corner is round (radius 10).
        let r = [10.0, 0.0, 0.0, 0.0];
        // Point on the bbox corner: outside the round TL, inside the square TR.
        let tl = sd_round_box(Vec2::new(-19.5, -19.5), h, r);
        let tr = sd_round_box(Vec2::new(19.5, -19.5), h, r);
        let br = sd_round_box(Vec2::new(19.5, 19.5), h, r);
        let bl = sd_round_box(Vec2::new(-19.5, 19.5), h, r);
        assert!(tl > 0.0, "tl corner cut away: {tl}");
        assert!(tr < 0.0 && br < 0.0 && bl < 0.0, "{tr} {br} {bl}");
        // Distance on the TL diagonal: centre of arc is (-10,-10), r 10.
        let expect = ((9.5f32 * 9.5) * 2.0).sqrt() - 10.0;
        assert!((tl - expect).abs() < 1e-4, "{tl} vs {expect}");
    }

    #[test]
    fn sd_corner_radii_are_not_swapped_between_corners() {
        // Four different radii. On each corner's diagonal the distance to the
        // arc is known exactly: dist(centre of arc) - r.
        let h = Vec2::new(30.0, 30.0);
        let r = [4.0, 8.0, 12.0, 16.0]; // tl, tr, br, bl
        let inset = 1.0;
        for (i, (sx, sy)) in [(-1.0f32, -1.0f32), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
            .into_iter()
            .enumerate()
        {
            let p = Vec2::new(sx * (30.0 - inset), sy * (30.0 - inset));
            let arc_c = Vec2::new(sx * (30.0 - r[i]), sy * (30.0 - r[i]));
            let expect = ((p.x - arc_c.x).powi(2) + (p.y - arc_c.y).powi(2)).sqrt() - r[i];
            let got = sd_round_box(p, h, r);
            assert!((got - expect).abs() < 1e-4, "corner {i}: {got} vs {expect}");
        }
    }

    #[test]
    fn circle_distance_is_radius_distance() {
        let r = 12.0;
        let h = Vec2::new(r, r);
        let rad = [r; 4];
        for (x, y) in [(0.0, 0.0), (6.0, 8.0), (-12.0, 0.0), (20.0, 15.0)] {
            let d = sd_round_box(Vec2::new(x, y), h, rad);
            let e = (x * x + y * y).sqrt() - r;
            assert!((d - e).abs() < 1e-4, "({x},{y}) {d} vs {e}");
        }
    }

    #[test]
    fn coverage_is_a_one_pixel_ramp() {
        assert_eq!(coverage(-1.0, 1.0), 1.0);
        assert_eq!(coverage(1.0, 1.0), 0.0);
        assert!((coverage(0.0, 1.0) - 0.5).abs() < 1e-6);
        assert!((coverage(0.25, 1.0) - 0.25).abs() < 1e-6);
        // A bigger pixel (px = 2 units) widens the ramp.
        assert!((coverage(0.5, 2.0) - 0.25).abs() < 1e-6);
    }

    #[test]
    fn clamp_scales_radii_that_do_not_fit() {
        let r = CornerRadii::uniform(30.0).clamped_to(40.0, 100.0);
        assert_eq!(r, [20.0; 4]);
        let r = CornerRadii::new(-5.0, 4.0, 4.0, 4.0).clamped_to(100.0, 100.0);
        assert_eq!(r[0], 0.0);
        assert_eq!(r[1], 4.0);
        // Fits: untouched.
        assert_eq!(
            CornerRadii::new(6.0, 6.0, 6.0, 6.0).clamped_to(50.0, 20.0),
            [6.0; 4]
        );
    }

    #[test]
    fn pill_radius_is_half_the_short_side() {
        match Shape::pill(Rect::new(0.0, 0.0, 60.0, 20.0), c(0., 0., 0., 1.)) {
            Shape::RoundRect { radii, .. } => assert_eq!(radii, CornerRadii::uniform(10.0)),
            _ => panic!(),
        }
        match Shape::pill(Rect::new(0.0, 0.0, 20.0, 60.0), c(0., 0., 0., 1.)) {
            Shape::RoundRect { radii, .. } => assert_eq!(radii, CornerRadii::uniform(10.0)),
            _ => panic!(),
        }
    }

    /// Sum shader-twin coverage over every pixel centre of a window and
    /// return the number of partially covered pixels too.
    fn raster_round_rect(
        half: Vec2,
        radii: [f32; 4],
        bw: f32,
        fill: Color,
        border: Color,
    ) -> (f32, usize) {
        let (w, h) = (half.x * 2.0 + 8.0, half.y * 2.0 + 8.0);
        let mut area = 0.0;
        let mut partial = 0;
        for j in 0..h as i32 {
            for i in 0..w as i32 {
                let p = Vec2::new(i as f32 + 0.5 - w * 0.5, j as f32 + 0.5 - h * 0.5);
                let px = shade_round_rect(p, half, radii, bw, fill, border, 1.0);
                area += px.a;
                if px.a > 0.001 && px.a < 0.999 {
                    partial += 1;
                }
            }
        }
        (area, partial)
    }

    #[test]
    fn circle_area_matches_pi_r_squared_and_has_antialiased_edge() {
        let r = 20.0;
        let (area, partial) = raster_round_rect(
            Vec2::new(r, r),
            [r; 4],
            0.0,
            c(1., 0., 0., 1.),
            Color::default(),
        );
        let expect = std::f32::consts::PI * r * r;
        assert!(
            (area - expect).abs() / expect < 0.01,
            "area {area} vs {expect}"
        );
        // Circumference ~126 px: nearly every edge pixel is partial.
        assert!(partial > 100, "partial edge pixels: {partial}");
    }

    #[test]
    fn rounded_rect_corner_removes_the_expected_area() {
        // 40x30 with all corners radius 8: area = w*h - (4 - pi) * r^2.
        let (area, _) = raster_round_rect(
            Vec2::new(20.0, 15.0),
            [8.0; 4],
            0.0,
            c(0., 0., 1., 1.),
            Color::default(),
        );
        let expect = 40.0 * 30.0 - (4.0 - std::f32::consts::PI) * 64.0;
        assert!((area - expect).abs() / expect < 0.005, "{area} vs {expect}");
    }

    #[test]
    fn pill_area_is_rect_plus_circle() {
        let (w, h) = (60.0f32, 20.0f32);
        let r = h * 0.5;
        let (area, _) = raster_round_rect(
            Vec2::new(w * 0.5, h * 0.5),
            [r; 4],
            0.0,
            c(0., 0., 0., 1.),
            Color::default(),
        );
        let expect = (w - h) * h + std::f32::consts::PI * r * r;
        assert!((area - expect).abs() / expect < 0.01, "{area} vs {expect}");
    }

    #[test]
    fn one_pixel_border_is_one_pixel_wide() {
        // Opaque white fill, opaque red border, square edge at x = -10.
        let half = Vec2::new(10.0, 10.0);
        let fill = c(1., 1., 1., 1.);
        let border = c(1., 0., 0., 1.);
        // Sum border contribution along a horizontal scanline through the middle.
        let mut red_width = 0.0;
        for i in -14..0 {
            let p = Vec2::new(i as f32 + 0.5, 0.0);
            let px = shade_round_rect(p, half, [0.0; 4], 1.0, fill, border, 1.0);
            // Border weight = alpha * (1 - g) since fill is white and border has g = 0.
            red_width += px.a * (1.0 - px.g);
        }
        assert!((red_width - 1.0).abs() < 1e-4, "border width {red_width}");
        // Interior pixel is pure fill, edge pixel centre (x = -9.5) is pure border.
        let inner = shade_round_rect(Vec2::new(0.0, 0.0), half, [0.0; 4], 1.0, fill, border, 1.0);
        assert_eq!((inner.r, inner.g, inner.a), (1.0, 1.0, 1.0));
        let edge = shade_round_rect(Vec2::new(-9.5, 0.0), half, [0.0; 4], 1.0, fill, border, 1.0);
        assert_eq!((edge.r, edge.g, edge.b, edge.a), (1.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn border_follows_rounded_corners() {
        // Ring area of a circle: pi*(r^2 - (r-bw)^2).
        let r = 20.0;
        let bw = 2.0;
        let (area, _) = raster_round_rect(
            Vec2::new(r, r),
            [r; 4],
            bw,
            c(0., 0., 0., 0.0),
            c(0., 0., 0., 1.),
        );
        let expect = std::f32::consts::PI * (r * r - (r - bw) * (r - bw));
        assert!((area - expect).abs() / expect < 0.02, "{area} vs {expect}");
    }

    #[test]
    fn translucent_fill_does_not_show_border_underneath() {
        let p = Vec2::new(0.0, 0.0);
        let px = shade_round_rect(
            p,
            Vec2::new(10.0, 10.0),
            [0.0; 4],
            1.0,
            c(0., 0., 1., 0.5),
            c(1., 0., 0., 1.),
            1.0,
        );
        assert_eq!((px.r, px.b, px.a), (0.0, 1.0, 0.5));
    }

    #[test]
    fn shadow_falls_off_smoothly_to_zero() {
        let half = Vec2::new(50.0, 30.0);
        let blur = 8.0;
        let at = |x: f32| shadow_alpha(Vec2::new(x, 0.0), half, [0.0; 4], blur);
        assert!(at(0.0) > 0.999);
        assert!((at(50.0) - 0.5).abs() < 1e-6);
        assert!(at(54.0) < at(50.0) && at(58.0) < at(54.0));
        assert!(at(58.0) < 1e-6);
        assert_eq!(at(80.0), 0.0);
    }

    #[test]
    fn round_rect_tessellates_to_one_padded_quad() {
        let s = Shape::rounded_rect(
            Rect::new(10.0, 20.0, 100.0, 40.0),
            CornerRadii::uniform(6.0),
            c(1., 1., 1., 1.),
        )
        .with_border(1.0, c(0., 0., 0., 1.));
        let (v, i) = s.tessellate();
        assert_eq!(v.len(), 4);
        assert_eq!(i, vec![0, 1, 2, 0, 2, 3]);
        assert_eq!(v[0].pos, Vec2::new(9.0, 19.0));
        assert_eq!(v[2].pos, Vec2::new(111.0, 61.0));
        assert_eq!(v[0].local, Vec2::new(-51.0, -21.0));
        assert_eq!(v[0].params, [50.0, 20.0, 1.0, 0.0]);
        assert_eq!(v[0].radii, [6.0; 4]);
    }

    #[test]
    fn border_wider_than_half_the_short_side_is_clamped() {
        let s = Shape::rounded_rect(
            Rect::new(0.0, 0.0, 10.0, 10.0),
            CornerRadii::ZERO,
            c(1., 1., 1., 1.),
        )
        .with_border(50.0, c(0., 0., 0., 1.));
        assert_eq!(s.tessellate().0[0].params[2], 5.0);
    }

    #[test]
    fn empty_rect_emits_nothing() {
        let s = Shape::rounded_rect(
            Rect::new(0.0, 0.0, 0.0, 10.0),
            CornerRadii::ZERO,
            c(1., 1., 1., 1.),
        );
        let (v, i) = s.tessellate();
        assert!(v.is_empty() && i.is_empty());
    }

    #[test]
    fn shadow_quad_covers_blur_and_is_offset() {
        let s = Shape::shadow(
            Rect::new(100.0, 100.0, 200.0, 100.0),
            CornerRadii::uniform(8.0),
            Vec2::new(0.0, 8.0),
            12.0,
            c(0., 0., 0., 0.2),
        );
        let (v, _) = s.tessellate();
        assert_eq!(v[0].kind, ShapeKind::Shadow);
        // Centre (200,150) + offset (0,8); half extents 100+13, 50+13.
        assert_eq!(v[0].pos, Vec2::new(200.0 - 113.0, 158.0 - 63.0));
        assert_eq!(v[2].pos, Vec2::new(200.0 + 113.0, 158.0 + 63.0));
        assert_eq!(v[0].params[3], 12.0);
    }

    #[test]
    fn write_floats_matches_attrib_table() {
        let (v, _) = Shape::pill(Rect::new(0., 0., 20., 10.), c(0.1, 0.2, 0.3, 0.4)).tessellate();
        let mut f = Vec::new();
        v[0].write_floats(&mut f);
        assert_eq!(f.len(), SHAPE_FLOATS);
        assert_eq!(
            SHAPE_ATTRIBS.iter().map(|a| a.1).sum::<usize>(),
            SHAPE_FLOATS
        );
        assert_eq!(&f[4..8], &[0.1, 0.2, 0.3, 0.4]);
        assert_eq!(f[20], ShapeKind::RoundRect as u8 as f32);
    }

    fn square() -> Vec<Vec2> {
        vec![
            Vec2::new(0., 0.),
            Vec2::new(10., 0.),
            Vec2::new(10., 10.),
            Vec2::new(0., 10.),
        ]
    }

    #[test]
    fn polygon_validation() {
        assert!(Polygon::new(square()).is_ok());
        let mut rev = square();
        rev.reverse();
        assert!(Polygon::new(rev).is_ok());
        assert_eq!(
            Polygon::new(vec![Vec2::new(0., 0.), Vec2::new(1., 1.)]),
            Err(PolygonError::TooFewPoints)
        );
        assert_eq!(
            Polygon::new(vec![
                Vec2::new(0., 0.),
                Vec2::new(5., 5.),
                Vec2::new(10., 10.)
            ]),
            Err(PolygonError::Degenerate)
        );
        // Arrow notch is concave but simple: accepted.
        let concave = vec![
            Vec2::new(0., 0.),
            Vec2::new(10., 0.),
            Vec2::new(5., 5.),
            Vec2::new(10., 10.),
            Vec2::new(0., 10.),
        ];
        let p = Polygon::new(concave).unwrap();
        assert!(!p.is_convex());
        assert!(Polygon::new(square()).unwrap().is_convex());
    }

    fn v(x: f32, y: f32) -> Vec2 {
        Vec2::new(x, y)
    }

    /// Notched chevron: flat right end, point on the left cut in by `d`.
    pub(super) fn notched() -> Vec<Vec2> {
        vec![
            v(0., 0.),
            v(46., 0.),
            v(60., 20.),
            v(46., 40.),
            v(0., 40.),
            v(14., 20.),
        ]
    }

    fn star() -> Vec<Vec2> {
        (0..10)
            .map(|i| {
                let a = i as f32 * std::f32::consts::PI / 5.0;
                let r = if i % 2 == 0 { 30.0 } else { 12.0 };
                v(40.0 + r * a.sin(), 40.0 - r * a.cos())
            })
            .collect()
    }

    fn tri_area(p: &[Vec2], t: [usize; 3]) -> f32 {
        let (a, b, c) = (p[t[0]], p[t[1]], p[t[2]]);
        ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() * 0.5
    }

    fn check_triangulation(pts: Vec<Vec2>, expect_tris: usize) {
        for rev in [false, true] {
            let mut q = pts.clone();
            if rev {
                q.reverse();
            }
            let poly = Polygon::new(q.clone()).unwrap();
            let tris = poly.triangulate();
            assert_eq!(tris.len(), expect_tris, "rev={rev}");
            let sum: f32 = tris.iter().map(|&t| tri_area(&q, t)).sum();
            assert!(
                (sum - poly.area()).abs() < 1e-3 * poly.area().max(1.0),
                "triangle area {sum} vs shoelace {} rev={rev}",
                poly.area()
            );
        }
    }

    #[test]
    fn triangulation_area_equals_shoelace_for_notched_star_and_convex() {
        check_triangulation(notched(), 4);
        check_triangulation(star(), 8);
        check_triangulation(square(), 2);
    }

    #[test]
    fn triangulation_handles_collinear_points() {
        // Square with extra collinear points on two sides, plus a notch.
        let pts = vec![
            v(0., 0.),
            v(5., 0.),
            v(10., 0.),
            v(10., 10.),
            v(10., 20.),
            v(0., 20.),
            v(0., 10.),
            v(6., 10.),
        ];
        let poly = Polygon::new(pts.clone()).unwrap();
        let tris = poly.triangulate();
        let sum: f32 = tris.iter().map(|&t| tri_area(&pts, t)).sum();
        assert!((sum - poly.area()).abs() < 1e-3, "{sum} vs {}", poly.area());
        // Collinear points on a convex outline.
        let sq = vec![v(0., 0.), v(5., 0.), v(10., 0.), v(10., 10.), v(0., 10.)];
        let poly = Polygon::new(sq.clone()).unwrap();
        let sum: f32 = poly.triangulate().iter().map(|&t| tri_area(&sq, t)).sum();
        assert!((sum - 100.0).abs() < 1e-3);
    }

    #[test]
    fn notched_polygon_is_concave_and_stars_are_concave() {
        assert!(!Polygon::new(notched()).unwrap().is_convex());
        assert!(!Polygon::new(star()).unwrap().is_convex());
    }

    #[test]
    fn self_intersecting_and_touching_outlines_are_refused() {
        // Bow-tie.
        assert_eq!(
            Polygon::new(vec![v(0., 0.), v(10., 10.), v(10., 0.), v(0., 10.)]),
            Err(PolygonError::SelfIntersecting)
        );
        // A vertex touching a non-adjacent edge.
        assert_eq!(
            Polygon::new(vec![
                v(0., 0.),
                v(10., 0.),
                v(10., 10.),
                v(5., 0.),
                v(0., 10.)
            ]),
            Err(PolygonError::SelfIntersecting)
        );
        // A spike folding back on its own edge.
        assert_eq!(
            Polygon::new(vec![v(0., 0.), v(10., 0.), v(5., 0.), v(5., 10.)]),
            Err(PolygonError::SelfIntersecting)
        );
        // Repeated point.
        assert_eq!(
            Polygon::new(vec![v(0., 0.), v(0., 0.), v(10., 0.), v(10., 10.)]),
            Err(PolygonError::Degenerate)
        );
    }

    #[test]
    fn feather_ring_touches_only_outline_edges_never_diagonals() {
        for pts in [notched(), star()] {
            let n = pts.len();
            let (verts, idx) = Shape::polygon(pts, c(0., 0., 0., 1.)).unwrap().tessellate();
            assert_eq!(verts.len(), 2 * n);
            // Triangles that use any outer (transparent) vertex.
            let mut ring = 0;
            for t in idx.chunks(3) {
                let outer: Vec<usize> = t.iter().map(|&k| k as usize).filter(|&k| k >= n).collect();
                if outer.is_empty() {
                    continue;
                }
                ring += 1;
                // All vertices of a ring triangle belong to one outline edge (i, i+1).
                let ids: Vec<usize> = t.iter().map(|&k| k as usize % n).collect();
                let i = *ids.iter().min().unwrap();
                let j = *ids.iter().max().unwrap();
                assert!(
                    j - i == 1 || (i == 0 && j == n - 1),
                    "ring triangle spans a diagonal: {ids:?}"
                );
            }
            assert_eq!(ring, 2 * n);
            // Fill triangles use only opaque vertices.
            for t in idx.chunks(3) {
                if t.iter().all(|&k| (k as usize) < n) {
                    assert!(t.iter().all(|&k| verts[k as usize].color.a == 1.0));
                }
            }
        }
    }

    #[test]
    fn concave_polygon_coverage_area_matches_shoelace_and_the_distance_twin() {
        for pts in [notched(), star()] {
            let poly = Polygon::new(pts.clone()).unwrap();
            let (verts, idx) = Shape::polygon(pts, c(0., 0., 0., 1.)).unwrap().tessellate();
            let (mut area_gpu, mut area_sd) = (0.0, 0.0);
            let mut partial = 0;
            for j in 0..90 {
                for i in 0..90 {
                    let (x, y) = (i as f32 + 0.5, j as f32 + 0.5);
                    area_gpu += raster_alpha(&verts, &idx, x, y);
                    let a = coverage(sd_polygon(&poly, v(x, y)), 1.0);
                    area_sd += a;
                    if a > 0.01 && a < 0.99 {
                        partial += 1;
                    }
                }
            }
            let expect = poly.area();
            assert!(
                (area_gpu - expect).abs() / expect < 0.02,
                "{area_gpu} vs {expect}"
            );
            assert!(
                (area_sd - expect).abs() / expect < 0.01,
                "{area_sd} vs {expect}"
            );
            assert!(partial > 40, "partial {partial}");
        }
    }

    #[test]
    fn no_seam_along_internal_diagonals() {
        let pts = notched();
        let poly = Polygon::new(pts.clone()).unwrap();
        let (verts, idx) = Shape::polygon(pts.clone(), c(0., 0., 0., 1.))
            .unwrap()
            .tessellate();
        let n = pts.len();
        let mut checked = 0;
        for t in poly.triangulate() {
            for e in 0..3 {
                let (a, b) = (t[e], t[(e + 1) % 3]);
                let boundary = (a + 1) % n == b || (b + 1) % n == a;
                if boundary {
                    continue;
                }
                for k in 1..40 {
                    let f = k as f32 / 40.0;
                    let (x, y) = (
                        pts[a].x + (pts[b].x - pts[a].x) * f,
                        pts[a].y + (pts[b].y - pts[a].y) * f,
                    );
                    if sd_polygon(&poly, v(x, y)) > -2.0 {
                        continue;
                    }
                    assert!(
                        raster_alpha(&verts, &idx, x, y) > 0.9999,
                        "seam at ({x},{y})"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 20, "checked {checked}");
    }

    #[test]
    fn polygon_fan_has_inner_opaque_and_outer_transparent_vertices() {
        let s = Shape::polygon(square(), c(0., 0., 1., 1.)).unwrap();
        let (v, i) = s.tessellate();
        assert_eq!(v.len(), 8);
        assert_eq!(i.len(), 3 * 2 + 6 * 4);
        assert!(v[..4].iter().all(|x| x.color.a == 1.0));
        assert!(v[4..].iter().all(|x| x.color.a == 0.0));
        assert!(v.iter().all(|x| x.kind == ShapeKind::Fan));
        assert!(i.iter().all(|&k| (k as usize) < v.len()));
    }

    #[test]
    fn polygon_feather_is_centred_on_the_outline_for_both_windings() {
        for rev in [false, true] {
            let mut pts = square();
            if rev {
                pts.reverse();
            }
            let (v, _) = Shape::polygon(pts, c(0., 0., 1., 1.)).unwrap().tessellate();
            let n = 4;
            for k in 0..n {
                let (a, b) = (v[k].pos, v[n + k].pos);
                // Outer ring lies outside the unit-square outline, inner inside.
                let outside = |p: Vec2| p.x < 0.0 || p.x > 10.0 || p.y < 0.0 || p.y > 10.0;
                assert!(outside(b) && !outside(a), "rev={rev} k={k} {a:?} {b:?}");
                // One pixel apart along the miter (sqrt2 at a right angle).
                let d = ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt();
                assert!((d - 2.0f32.sqrt()).abs() < 1e-4, "{d}");
            }
        }
    }

    /// Rasterise the fan with barycentric interpolation of alpha at pixel centres.
    fn raster_alpha(verts: &[ShapeVertex], idx: &[u32], x: f32, y: f32) -> f32 {
        let mut best = 0.0f32;
        for t in idx.chunks(3) {
            let (a, b, c) = (
                verts[t[0] as usize],
                verts[t[1] as usize],
                verts[t[2] as usize],
            );
            let d = (b.pos.y - c.pos.y) * (a.pos.x - c.pos.x)
                + (c.pos.x - b.pos.x) * (a.pos.y - c.pos.y);
            if d.abs() < 1e-9 {
                continue;
            }
            let l1 =
                ((b.pos.y - c.pos.y) * (x - c.pos.x) + (c.pos.x - b.pos.x) * (y - c.pos.y)) / d;
            let l2 =
                ((c.pos.y - a.pos.y) * (x - c.pos.x) + (a.pos.x - c.pos.x) * (y - c.pos.y)) / d;
            let l3 = 1.0 - l1 - l2;
            if l1 >= 0.0 && l2 >= 0.0 && l3 >= 0.0 {
                best = best.max(l1 * a.color.a + l2 * b.color.a + l3 * c.color.a);
            }
        }
        best
    }

    #[test]
    fn chevron_area_is_close_to_analytic_and_edge_is_antialiased() {
        let rect = Rect::new(4.3, 4.3, 60.0, 30.0);
        let depth = 12.0;
        let s = Shape::chevron_right(rect, depth, c(0., 0., 0., 1.)).unwrap();
        let (v, i) = s.tessellate();
        let mut area = 0.0;
        let mut partial = 0;
        for j in 0..48 {
            for k in 0..80 {
                let a = raster_alpha(&v, &i, k as f32 + 0.5, j as f32 + 0.5);
                area += a;
                if a > 0.01 && a < 0.99 {
                    partial += 1;
                }
            }
        }
        let expect = (rect.w - depth) * rect.h + 0.5 * depth * rect.h;
        assert!((area - expect).abs() / expect < 0.02, "{area} vs {expect}");
        assert!(partial > 50, "partial pixels {partial}");
    }
}
