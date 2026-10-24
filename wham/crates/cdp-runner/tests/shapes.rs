//! Pixel tests for the shape primitives, run on a real GPU context in
//! Chromium (SwiftShader when headless).
//!
//! The harness builds a [`Batch`] with wham-core, packs the shape vertices
//! exactly as the renderer does (`ShapeVertex::write_floats`, attribute table
//! `SHAPE_ATTRIBS`), compiles the same GLSL (`wham_core::shape::glsl`), draws
//! them with ONE draw call, and reads the pixels back over CDP.
//!
//! What this does not cover: the wasm `Renderer` object itself. The repo has
//! no wasm-bindgen CLI step in the test run, so the page cannot load the
//! built module. The renderer's shape path uses the same shader, the same
//! packing and the same attribute table as this harness.
//!
//! A missing Chromium is a test failure, as in CI (`CDP_CHROME_BIN`).

use std::time::Duration;
use wham_core::batch::Batch;
use wham_core::shape::{self, glsl, CornerRadii, Polygon, Shape, SHAPE_ATTRIBS, SHAPE_FLOATS};
use wham_core::types::{Color, Rect, Vec2};

const W: usize = 230;
const H: usize = 190;

struct Image {
    w: usize,
    h: usize,
    rgb: Vec<[u8; 3]>,
}

impl Image {
    fn at(&self, x: usize, y: usize) -> [u8; 3] {
        self.rgb[y * self.w + x]
    }
    /// Darkness of a pixel on a white background, 0..1, from the green channel.
    fn ink(&self, x: usize, y: usize) -> f32 {
        1.0 - self.at(x, y)[1] as f32 / 255.0
    }
}

fn col(r: f32, g: f32, b: f32, a: f32) -> Color {
    Color::rgba(r, g, b, a)
}

const BLUE: Color = Color {
    r: 0.2,
    g: 0.4,
    b: 0.8,
    a: 1.0,
};
const RED: Color = Color {
    r: 1.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};
const WHITE: Color = Color {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};
const BLACK: Color = Color {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

/// Scene geometry in CSS pixels, scaled to device pixels by `s`.
struct Scene {
    s: f32,
    batch: Batch,
}

fn r(s: f32, x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect::new(x * s, y * s, w * s, h * s)
}

/// Concave chevron step with a notched left edge, in device pixels.
fn notched(s: f32) -> Vec<Vec2> {
    [
        (0.0, 0.0),
        (46.0, 0.0),
        (60.0, 20.0),
        (46.0, 40.0),
        (0.0, 40.0),
        (14.0, 20.0),
    ]
    .iter()
    .map(|&(x, y)| Vec2::new((10.3 + x) * s, (125.3 + y) * s))
    .collect()
}

fn scene(s: f32) -> Scene {
    let mut b = Batch::default();
    // A: per-corner radii, square top-left.
    b.push_shape(
        &Shape::rounded_rect(
            r(s, 10.0, 10.0, 60.0, 40.0),
            CornerRadii::new(0.0, 16.0 * s, 8.0 * s, 16.0 * s),
            BLUE,
        ),
        None,
    );
    // B: pill.
    b.push_shape(&Shape::pill(r(s, 90.0, 10.0, 60.0, 20.0), BLUE), None);
    // C: black circle.
    b.push_shape(
        &Shape::circle(Vec2::new(190.0 * s, 30.0 * s), 20.0 * s, BLACK),
        None,
    );
    // D: white box with a 1 css pixel red border.
    b.push_shape(
        &Shape::rounded_rect(
            r(s, 10.0, 70.0, 60.0, 40.0),
            CornerRadii::uniform(6.0 * s),
            WHITE,
        )
        .with_border(1.0 * s, RED),
        None,
    );
    // E: black chevron.
    b.push_shape(
        &Shape::chevron_right(r(s, 90.3, 70.3, 60.0, 40.0), 14.0 * s, BLACK).unwrap(),
        None,
    );
    // F: shadow under a white card.
    b.push_shape(
        &Shape::shadow(
            r(s, 165.0, 70.0, 45.0, 40.0),
            CornerRadii::uniform(8.0 * s),
            Vec2::new(0.0, 6.0 * s),
            8.0 * s,
            col(0.0, 0.0, 0.0, 0.5),
        ),
        None,
    );
    b.push_shape(
        &Shape::rounded_rect(
            r(s, 165.0, 70.0, 45.0, 40.0),
            CornerRadii::uniform(8.0 * s),
            WHITE,
        )
        .with_border(1.0 * s, col(0.8, 0.8, 0.8, 1.0)),
        None,
    );
    // G: notched (concave) chevron.
    b.push_shape(
        &Shape::polygon(notched(s), BLACK).expect("notched chevron is a simple polygon"),
        None,
    );
    Scene { s, batch: b }
}

fn render(batch: &Batch, w: usize, h: usize, frag: &str) -> Result<Image, String> {
    let mut verts: Vec<f32> = Vec::new();
    for v in &batch.shape_vertices {
        v.write_floats(&mut verts);
    }
    let attribs: Vec<(&str, usize)> = SHAPE_ATTRIBS.to_vec();
    let cfg = serde_json::json!({
        "w": w, "h": h,
        "vert": glsl::VERT, "frag": frag,
        "verts": verts, "indices": batch.shape_indices,
        "attribs": attribs, "floats": SHAPE_FLOATS,
    });
    let js = format!(
        "(function(){{try{{const cfg={cfg};{body}}}catch(e){{return 'ERR:'+e;}}}})()",
        cfg = cfg,
        body = BODY
    );
    // One Chromium at a time: parallel launches time out on a busy host.
    let _guard = CHROME.lock().unwrap_or_else(|e| e.into_inner());
    let mut session = launch_with_retry();
    let out = session.eval_string(&js, Duration::from_secs(30))?;
    if out.starts_with("ERR:") {
        return Err(out);
    }
    let bytes = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(out.as_bytes())
            .map_err(|e| e.to_string())?
    };
    assert_eq!(bytes.len(), w * h * 4, "pixel buffer size");
    // readPixels is bottom-up.
    let mut rgb = Vec::with_capacity(w * h);
    for y in 0..h {
        let row = (h - 1 - y) * w * 4;
        for x in 0..w {
            let i = row + x * 4;
            rgb.push([bytes[i], bytes[i + 1], bytes[i + 2]]);
        }
    }
    Ok(Image { w, h, rgb })
}

static CHROME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Launch Chromium, retrying a slow start. A missing binary still fails.
fn launch_with_retry() -> cdp_runner::BrowserSession {
    let mut last = String::new();
    for _ in 0..3 {
        match cdp_runner::BrowserSession::launch(&cdp_runner::Config {
            start_server: false,
            ..cdp_runner::Config::default()
        }) {
            Ok(s) => return s,
            Err(e) if e == "chrome binary not found" => {
                panic!("Chromium must be available (set CDP_CHROME_BIN): {e}")
            }
            Err(e) => last = e,
        }
    }
    panic!("Chromium failed to start: {last}");
}

const BODY: &str = "const W=cfg.w,H=cfg.h;const c=document.createElement('canvas');c.width=W;c.height=H;document.body.appendChild(c);\
const gl=c.getContext('webgl2',{alpha:false,antialias:false,preserveDrawingBuffer:true});if(!gl)return 'ERR:no webgl2';\
function sh(t,src){const s=gl.createShader(t);gl.shaderSource(s,src);gl.compileShader(s);if(!gl.getShaderParameter(s,gl.COMPILE_STATUS))throw new Error(gl.getShaderInfoLog(s));return s;}\
const p=gl.createProgram();gl.attachShader(p,sh(gl.VERTEX_SHADER,cfg.vert));gl.attachShader(p,sh(gl.FRAGMENT_SHADER,cfg.frag));gl.linkProgram(p);\
if(!gl.getProgramParameter(p,gl.LINK_STATUS))throw new Error(gl.getProgramInfoLog(p));gl.useProgram(p);\
const vao=gl.createVertexArray();gl.bindVertexArray(vao);\
const vb=gl.createBuffer();gl.bindBuffer(gl.ARRAY_BUFFER,vb);gl.bufferData(gl.ARRAY_BUFFER,new Float32Array(cfg.verts),gl.STATIC_DRAW);\
const ib=gl.createBuffer();gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER,ib);gl.bufferData(gl.ELEMENT_ARRAY_BUFFER,new Uint32Array(cfg.indices),gl.STATIC_DRAW);\
let off=0;const stride=cfg.floats*4;for(const [n,k] of cfg.attribs){const l=gl.getAttribLocation(p,n);if(l>=0){gl.enableVertexAttribArray(l);gl.vertexAttribPointer(l,k,gl.FLOAT,false,stride,off);}off+=k*4;}\
gl.uniform2f(gl.getUniformLocation(p,'u_resolution'),W,H);gl.viewport(0,0,W,H);\
gl.enable(gl.BLEND);gl.blendFunc(gl.SRC_ALPHA,gl.ONE_MINUS_SRC_ALPHA);gl.clearColor(1,1,1,1);gl.clear(gl.COLOR_BUFFER_BIT);\
gl.drawElements(gl.TRIANGLES,cfg.indices.length,gl.UNSIGNED_INT,0);\
const px=new Uint8Array(W*H*4);gl.readPixels(0,0,W,H,gl.RGBA,gl.UNSIGNED_BYTE,px);\
let s='';for(let i=0;i<px.length;i+=8192)s+=String.fromCharCode.apply(null,px.subarray(i,i+8192));return btoa(s);";

fn render_scene(sc: &Scene, frag: &str) -> Image {
    // One command, one draw call, for every shape in the scene.
    assert_eq!(
        sc.batch.commands.len(),
        1,
        "all shapes must batch into one draw call"
    );
    render(
        &sc.batch,
        (W as f32 * sc.s) as usize,
        (H as f32 * sc.s) as usize,
        frag,
    )
    .unwrap_or_else(|e| panic!("render failed: {e}"))
}

fn lerp_white(c: f32, a: f32) -> f32 {
    1.0 * (1.0 - a) + c * a
}

/// Expected pixel of a rounded rectangle over white, from the CPU twin.
fn expect_rrect(
    x: usize,
    y: usize,
    rect: Rect,
    radii: [f32; 4],
    bw: f32,
    fill: Color,
    border: Color,
) -> [f32; 3] {
    let c = rect.center();
    let local = Vec2::new(x as f32 + 0.5 - c.x, y as f32 + 0.5 - c.y);
    let px = shape::shade_round_rect(
        local,
        Vec2::new(rect.w * 0.5, rect.h * 0.5),
        radii,
        bw,
        fill,
        border,
        1.0,
    );
    [
        lerp_white(px.r, px.a),
        lerp_white(px.g, px.a),
        lerp_white(px.b, px.a),
    ]
}

fn assert_matches_twin(
    img: &Image,
    name: &str,
    rect: Rect,
    radii: [f32; 4],
    bw: f32,
    fill: Color,
    border: Color,
) {
    let mut worst = 0.0f32;
    let mut at = (0, 0);
    let (x0, y0) = (
        (rect.x - 3.0).max(0.0) as usize,
        (rect.y - 3.0).max(0.0) as usize,
    );
    let (x1, y1) = (
        ((rect.x + rect.w + 3.0) as usize).min(img.w),
        ((rect.y + rect.h + 3.0) as usize).min(img.h),
    );
    for y in y0..y1 {
        for x in x0..x1 {
            let e = expect_rrect(x, y, rect, radii, bw, fill, border);
            let g = img.at(x, y);
            for k in 0..3 {
                let d = (g[k] as f32 / 255.0 - e[k]).abs();
                if d > worst {
                    worst = d;
                    at = (x, y);
                }
            }
        }
    }
    assert!(
        worst < 8.0 / 255.0,
        "{name}: GPU differs from the CPU twin by {worst:.3} at {at:?}"
    );
}

fn clamp_radii(rd: CornerRadii, rect: Rect) -> [f32; 4] {
    rd.clamped_to(rect.w, rect.h)
}

fn check_scale(s: f32, frag: &str) {
    let sc = scene(s);
    let img = render_scene(&sc, frag);
    let px = |v: f32| (v * s) as usize;

    // A: per-corner radius. Top-left is square, the others are cut.
    let a = r(s, 10.0, 10.0, 60.0, 40.0);
    let a_rad = clamp_radii(CornerRadii::new(0.0, 16.0 * s, 8.0 * s, 16.0 * s), a);
    assert_eq!(
        img.at(px(10.0) + 1, px(10.0) + 1)[2],
        204,
        "A square corner filled (s={s})"
    );
    assert_eq!(
        img.at(px(69.0) + (s as usize - 1), px(10.0) + 1),
        [255, 255, 255],
        "A rounded corner cut (s={s})"
    );
    assert_eq!(
        img.at(px(40.0), px(30.0)),
        [51, 102, 204],
        "A interior (s={s})"
    );
    assert_matches_twin(&img, "A", a, a_rad, 0.0, BLUE, Color::default());

    // B: pill.
    let b = r(s, 90.0, 10.0, 60.0, 20.0);
    let b_rad = [10.0 * s; 4];
    assert_eq!(
        img.at(px(90.0), px(10.0)),
        [255, 255, 255],
        "B bbox corner is empty (s={s})"
    );
    assert_eq!(
        img.at(px(90.0) + (s as usize), px(20.0)),
        [51, 102, 204],
        "B round end filled (s={s})"
    );
    assert_matches_twin(&img, "B", b, b_rad, 0.0, BLUE, Color::default());

    // C: circle area and edge anti-aliasing.
    let rad = 20.0 * s;
    let mut area = 0.0f32;
    for y in px(5.0)..px(55.0) {
        for x in px(165.0)..px(215.0) {
            let k = img.ink(x, y);
            area += k;
        }
    }
    let expect = std::f32::consts::PI * rad * rad;
    assert!(
        (area - expect).abs() / expect < 0.01,
        "C area {area} vs {expect} (s={s})"
    );
    // D: 1 css pixel border is s device pixels wide, on all four sides.
    let d = r(s, 10.0, 70.0, 60.0, 40.0);
    let d_rad = clamp_radii(CornerRadii::uniform(6.0 * s), d);
    let row = px(90.0);
    let left: f32 = (px(8.0)..px(16.0))
        .map(|x| 1.0 - img.at(x, row)[1] as f32 / 255.0)
        .sum();
    assert!(
        (left - s).abs() < 0.12,
        "D left border width {left} (s={s})"
    );
    let col_x = px(40.0);
    let top: f32 = (px(68.0)..px(76.0))
        .map(|y| 1.0 - img.at(col_x, y)[1] as f32 / 255.0)
        .sum();
    assert!((top - s).abs() < 0.12, "D top border width {top} (s={s})");
    assert_eq!(
        img.at(px(40.0), px(90.0)),
        [255, 255, 255],
        "D interior is the fill (s={s})"
    );
    assert_matches_twin(&img, "D", d, d_rad, 1.0 * s, WHITE, RED);

    // E: chevron area and anti-aliased diagonal edge.
    let mut earea = 0.0f32;
    for y in px(65.0)..px(115.0) {
        for x in px(85.0)..px(155.0) {
            let k = img.ink(x, y);
            earea += k;
        }
    }
    let (cw, ch, depth) = (60.0 * s, 40.0 * s, 14.0 * s);
    let eexpect = (cw - depth) * ch + 0.5 * depth * ch;
    assert!(
        (earea - eexpect).abs() / eexpect < 0.02,
        "E area {earea} vs {eexpect} (s={s})"
    );

    // F: shadow darkens below the card, decreasing with distance, and is gone far away.
    let sx = px(187.0);
    let bottom = px(110.0);
    let step = (3.0 * s) as usize;
    let samples: Vec<f32> = (1..=4).map(|i| img.ink(sx, bottom + i * step)).collect();
    assert!(
        samples[0] > 0.1,
        "F shadow visible under the card: {samples:?} (s={s})"
    );
    assert!(
        samples.windows(2).all(|w| w[0] > w[1]),
        "F shadow decreases with distance: {samples:?} (s={s})"
    );
    assert!(samples[0] < 0.5, "F shadow is soft, not solid: {samples:?}");
    assert_eq!(
        img.at(px(100.0), px(130.0)),
        [255, 255, 255],
        "F far from shadow is clean (s={s})"
    );
    // The card covers the shadow.
    assert_eq!(
        img.at(sx, px(90.0)),
        [255, 255, 255],
        "F card hides the shadow (s={s})"
    );
}

/// Count pixels in a window whose ink is strictly between background and full.
fn partial_pixels(img: &Image, x: std::ops::Range<usize>, y: std::ops::Range<usize>) -> usize {
    let mut n = 0;
    for yy in y {
        for xx in x.clone() {
            let k = img.ink(xx, yy);
            if k > 0.02 && k < 0.98 {
                n += 1;
            }
        }
    }
    n
}

fn check_edges(s: f32, frag: &str) {
    assert_edges(&render_scene(&scene(s), frag), s);
}

fn assert_edges(img: &Image, s: f32) {
    let px = |v: f32| (v * s) as usize;
    // Circle: about one partial pixel per pixel of circumference.
    let rad = 20.0 * s;
    let c = partial_pixels(img, px(165.0)..px(215.0), px(5.0)..px(55.0));
    assert!(
        c as f32 > 1.5 * rad,
        "circle needs anti-aliased edge pixels: {c} partial, circumference {} (s={s})",
        2.0 * std::f32::consts::PI * rad
    );
    // Chevron diagonals.
    let e = partial_pixels(img, px(85.0)..px(155.0), px(65.0)..px(115.0));
    assert!(
        e > 20 * s as usize,
        "chevron needs anti-aliased edge pixels: {e} (s={s})"
    );
}

#[test]
fn edges_are_antialiased_at_1x() {
    check_edges(1.0, glsl::FRAG);
}

#[test]
fn edges_are_antialiased_at_2x() {
    check_edges(2.0, glsl::FRAG);
}

#[test]
fn shapes_render_correctly_at_1x() {
    check_scale(1.0, glsl::FRAG);
}

#[test]
fn shapes_render_correctly_at_2x() {
    check_scale(2.0, glsl::FRAG);
}

#[test]
fn scene_is_one_draw_command() {
    for s in [1.0, 2.0] {
        let sc = scene(s);
        assert_eq!(sc.batch.commands.len(), 1);
        assert!(sc.batch.vertices.is_empty());
    }
}

fn check_notched(s: f32, frag: &str) {
    let img = render_scene(&scene(s), frag);
    let pts = notched(s);
    let poly = Polygon::new(pts.clone()).unwrap();
    assert!(!poly.is_convex());
    let px = |v: f32| (v * s) as usize;
    // The notch is empty (a convex fan would fill it); the body is solid.
    assert_eq!(
        img.at(px(10.3 + 4.0), px(145.3)),
        [255, 255, 255],
        "notch is empty (s={s})"
    );
    assert_eq!(
        img.at(px(10.3 + 30.0), px(145.3)),
        [0, 0, 0],
        "body is filled (s={s})"
    );

    // Compare every pixel with the CPU distance twin.
    let (mut area, mut bad, mut worst) = (0.0f32, 0usize, 0.0f32);
    for y in px(120.0)..px(172.0) {
        for x in px(5.0)..px(80.0) {
            let want = shape::coverage(
                shape::sd_polygon(&poly, Vec2::new(x as f32 + 0.5, y as f32 + 0.5)),
                1.0,
            );
            let got = img.ink(x, y);
            area += got;
            let d = (got - want).abs();
            // Miter corners at the vertices differ from the round-corner twin.
            let near_vertex = pts
                .iter()
                .any(|v| (v.x - x as f32 - 0.5).hypot(v.y - y as f32 - 0.5) < 3.0 * s);
            if near_vertex {
                continue;
            }
            worst = worst.max(d);
            if d > 0.08 {
                bad += 1;
            }
        }
    }
    assert!(
        bad == 0,
        "GPU differs from the CPU twin at {bad} pixels away from vertices, worst {worst} (s={s})"
    );
    assert!(
        (area - poly.area()).abs() / poly.area() < 0.015,
        "area {area} vs shoelace {} (s={s})",
        poly.area()
    );
}

fn check_notched_edges(s: f32, frag: &str) {
    assert_notched_edges(&render_scene(&scene(s), frag), s);
}

fn assert_notched_edges(img: &Image, s: f32) {
    let px = |v: f32| (v * s) as usize;
    let n = partial_pixels(img, px(5.0)..px(80.0), px(120.0)..px(172.0));
    assert!(
        n > 40 * s as usize,
        "notched polygon needs anti-aliased edge pixels: {n} (s={s})"
    );
}

/// Sample along every triangulation diagonal: the fill must be fully opaque.
fn check_notched_seam(s: f32, frag: &str) {
    let img = render_scene(&scene(s), frag);
    let pts = notched(s);
    let poly = Polygon::new(pts.clone()).unwrap();
    let n = pts.len();
    let mut checked = 0;
    for t in poly.triangulate() {
        for e in 0..3 {
            let (a, b) = (t[e], t[(e + 1) % 3]);
            if (a + 1) % n == b || (b + 1) % n == a {
                continue;
            }
            for k in 1..200 {
                let f = k as f32 / 200.0;
                let p = Vec2::new(
                    pts[a].x + (pts[b].x - pts[a].x) * f,
                    pts[a].y + (pts[b].y - pts[a].y) * f,
                );
                if shape::sd_polygon(&poly, p) > -2.0 * s {
                    continue;
                }
                // Check the pixel under the point and its four neighbours.
                for (dx, dy) in [(0i32, 0i32), (1, 0), (-1, 0), (0, 1), (0, -1)] {
                    let (x, y) = ((p.x as i32 + dx) as usize, (p.y as i32 + dy) as usize);
                    assert!(
                        img.ink(x, y) > 0.995,
                        "seam pixel ({x},{y}) ink {} (s={s})",
                        img.ink(x, y)
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 100, "diagonal samples checked: {checked}");
}

#[test]
fn notched_polygon_matches_cpu_twin_at_1x() {
    check_notched(1.0, glsl::FRAG);
}

#[test]
fn notched_polygon_matches_cpu_twin_at_2x() {
    check_notched(2.0, glsl::FRAG);
}

#[test]
fn notched_polygon_edges_are_antialiased_at_1x_and_2x() {
    check_notched_edges(1.0, glsl::FRAG);
    check_notched_edges(2.0, glsl::FRAG);
}

#[test]
fn notched_polygon_has_no_seam_along_diagonals_at_1x_and_2x() {
    check_notched_seam(1.0, glsl::FRAG);
    check_notched_seam(2.0, glsl::FRAG);
}

/// The production fragment shader with anti-aliasing switched off. SDF
/// coverage becomes a hard step on the signed distance instead of a
/// one-pixel ramp, and the polygon feather's vertex alpha is snapped to 1.
fn aliased_frag() -> String {
    let hard = "float coverage(float d, float px) {\n  return d < 0.0 ? 1.0 : 0.0;\n}";
    let (before, rest) = glsl::FRAG
        .split_once("float coverage(float d, float px) {")
        .expect("coverage function in FRAG");
    let (_, after) = rest.split_once('}').expect("coverage body");
    let frag = format!("{before}{hard}{after}");
    let poly = "fragColor = v_color;";
    assert!(frag.contains(poly), "polygon fill in FRAG");
    frag.replace(
        poly,
        "fragColor = vec4(v_color.rgb, v_color.a > 0.0 ? 1.0 : 0.0);",
    )
}

/// Defeat run: with anti-aliasing disabled the edge tests must fail at both
/// scales. This proves the edge tests measure the anti-aliasing and not the
/// mere presence of a shape.
#[test]
fn edge_tests_fail_without_antialiasing() {
    let frag = aliased_frag();
    assert_ne!(frag, glsl::FRAG);
    for s in [1.0f32, 2.0] {
        // Render outside the catch so a missing Chromium or a shader error
        // fails this test instead of counting as the expected failure.
        let img = render_scene(&scene(s), &frag);
        let r = std::panic::catch_unwind(|| assert_edges(&img, s));
        assert!(
            r.is_err(),
            "edge test must fail without anti-aliasing (s={s})"
        );
        let r = std::panic::catch_unwind(|| assert_notched_edges(&img, s));
        assert!(
            r.is_err(),
            "notched edge test must fail without anti-aliasing (s={s})"
        );
    }
}
