use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    HtmlCanvasElement, WebGl2RenderingContext as Gl, WebGlBuffer, WebGlProgram, WebGlShader,
    WebGlTexture, WebGlUniformLocation, WebGlVertexArrayObject,
};
use wham_core::shape::{glsl as shape_glsl, SHAPE_ATTRIBS, SHAPE_FLOATS};

use ui_core::batch::{Batch, DirtyTracker, DrawCmd, Material, Quad};
use ui_core::types::Rect;

use crate::atlas::TextAtlas;
use crate::icon_atlas::IconAtlas;
use crate::vertex_upload::{pack_vertices, UploadPlan, VertexShadow};

pub struct Renderer {
    gl: Gl,
    program: WebGlProgram,
    /// Double-buffered vertex buffer objects.
    ///
    /// Alternating between two VBOs each frame avoids a GPU pipeline stall:
    /// the GPU can rasterize frame N from `vbos[read_slot]` while the CPU
    /// uploads frame N+1 data into `vbos[write_slot]`.  The slot indices are
    /// flipped by [`next_slot`] at the start of every render.
    vbos: [WebGlBuffer; 2],
    /// Double-buffered index buffer objects (mirrors `vbos`).
    ibos: [WebGlBuffer; 2],
    /// Index of the VBO/IBO pair currently being written (0 or 1).
    write_slot: usize,
    atlas: TextAtlas,
    /// One GPU texture per atlas page.
    atlas_textures: Vec<WebGlTexture>,
    icon_atlas: IconAtlas,
    icon_texture: WebGlTexture,
    width: f32,
    height: f32,
    context_valid: bool,

    // -----------------------------------------------------------------------
    // Cached uniform and attribute locations.
    //
    // Uniform/attrib locations are stable for the lifetime of a linked
    // program.  They MUST be queried once at init time (or after context
    // restoration via `reinitialize`) and stored here.
    //
    // NEVER call gl.get_uniform_location() or gl.get_attrib_location() on
    // the hot (per-frame) render path — those are string lookups into the
    // driver's symbol table and have measurable cost.
    //
    // When adding a new uniform or attribute to a shader, add its cached
    // location field here and populate it in `cache_locations()`.
    // -----------------------------------------------------------------------
    /// `u_resolution` — canvas size in pixels; set once per frame.
    uloc_resolution: Option<WebGlUniformLocation>,
    /// `u_material` — selects solid / text-atlas / icon-atlas mode.
    uloc_material: Option<WebGlUniformLocation>,
    /// `u_text_atlas` — sampler for the glyph atlas (texture unit 0).
    uloc_text_atlas: Option<WebGlUniformLocation>,
    /// `u_icon_atlas` — sampler for the icon atlas (texture unit 1).
    uloc_icon_atlas: Option<WebGlUniformLocation>,

    /// `a_pos` attribute index.
    aloc_pos: u32,
    /// `a_uv` attribute index.
    aloc_uv: u32,
    /// `a_color` attribute index.
    aloc_color: u32,
    /// `a_flags` attribute index.
    aloc_flags: u32,

    /// What each VBO slot holds on the GPU, so a frame uploads only what differs.
    vertex_shadow: VertexShadow,
    /// Number of u32 indices allocated in each IBO slot.
    ibo_capacity_indices: [usize; 2],

    // -----------------------------------------------------------------------
    // Instanced rendering resources.
    //
    // Repeated solid primitives (e.g. a column of buttons or text inputs that
    // share the same size) are drawn with a single `drawElementsInstanced`
    // call.  A unit quad (one 1×1 quad at the origin) is uploaded once;
    // per-instance attributes carry the rect and color offset for each
    // primitive.
    //
    // Minimum number of quads in a DrawCmd before the instanced path is
    // chosen over the regular per-vertex path.
    // -----------------------------------------------------------------------
    /// Shader program for instanced solid-quad drawing.
    inst_program: WebGlProgram,
    /// Per-instance attribute buffer: [x, y, w, h, r, g, b, a] × N instances.
    inst_attr_vbo: WebGlBuffer,
    /// Unit quad vertex buffer (four corners of a 0..1 × 0..1 quad).
    unit_quad_vbo: WebGlBuffer,
    /// Unit quad index buffer (two triangles: 0,1,2 / 0,2,3).
    unit_quad_ibo: WebGlBuffer,
    /// Vertex array object that owns every attribute pointer, divisor and the element
    /// buffer binding of the instanced draw. Attribute state is global without a VAO, and
    /// the two programs share attribute locations, so the instanced setup used to overwrite
    /// the main program's pointers and every later draw read the wrong buffer.
    inst_vao: WebGlVertexArrayObject,

    /// Cached `u_resolution` location in the instanced program.
    inst_uloc_resolution: Option<WebGlUniformLocation>,
    /// Cached `a_local_pos` location in the instanced program.
    inst_aloc_local_pos: u32,
    /// Cached `a_inst_rect` location in the instanced program.
    inst_aloc_inst_rect: u32,
    /// Cached `a_inst_color` location in the instanced program.
    inst_aloc_inst_color: u32,

    // -----------------------------------------------------------------------
    // Shape path (`Material::Shape`): SDF rounded rectangles, shadows and
    // polygon fans. Own program, own buffers, and a VAO so its attribute
    // pointers never disturb the main program's default-VAO state.
    // -----------------------------------------------------------------------
    shape: ShapeGpu,
}

/// GPU resources of the shape path.
struct ShapeGpu {
    program: WebGlProgram,
    vao: WebGlVertexArrayObject,
    vbo: WebGlBuffer,
    ibo: WebGlBuffer,
    uloc_resolution: Option<WebGlUniformLocation>,
}

impl ShapeGpu {
    fn new(gl: &Gl) -> Result<Self, JsValue> {
        let program = link_program(gl, shape_glsl::VERT, shape_glsl::FRAG)?;
        let vao = gl
            .create_vertex_array()
            .ok_or_else(|| JsValue::from_str("no shape vao"))?;
        let vbo = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("no shape vbo"))?;
        let ibo = gl
            .create_buffer()
            .ok_or_else(|| JsValue::from_str("no shape ibo"))?;
        // Attribute layout comes from the same table the pixel test uses.
        gl.bind_vertex_array(Some(&vao));
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&vbo));
        gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&ibo));
        let stride = (SHAPE_FLOATS * 4) as i32;
        let mut offset = 0;
        for (name, comps) in SHAPE_ATTRIBS {
            let loc = gl.get_attrib_location(&program, name);
            if loc >= 0 {
                gl.enable_vertex_attrib_array(loc as u32);
                gl.vertex_attrib_pointer_with_i32(
                    loc as u32,
                    comps as i32,
                    Gl::FLOAT,
                    false,
                    stride,
                    offset,
                );
            }
            offset += (comps * 4) as i32;
        }
        gl.bind_vertex_array(None);
        let uloc_resolution = gl.get_uniform_location(&program, "u_resolution");
        Ok(Self {
            program,
            vao,
            vbo,
            ibo,
            uloc_resolution,
        })
    }

    /// Upload this frame's shape vertices and indices.
    fn upload(&self, gl: &Gl, batch: &Batch) {
        if batch.shape_indices.is_empty() {
            return;
        }
        let mut data: Vec<f32> = Vec::with_capacity(batch.shape_vertices.len() * SHAPE_FLOATS);
        for v in &batch.shape_vertices {
            v.write_floats(&mut data);
        }
        gl.bind_vertex_array(Some(&self.vao));
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbo));
        unsafe {
            let arr = js_sys::Float32Array::view(&data);
            gl.buffer_data_with_array_buffer_view(Gl::ARRAY_BUFFER, &arr, Gl::DYNAMIC_DRAW);
        }
        gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&self.ibo));
        unsafe {
            let arr = js_sys::Uint32Array::view(&batch.shape_indices);
            gl.buffer_data_with_array_buffer_view(Gl::ELEMENT_ARRAY_BUFFER, &arr, Gl::DYNAMIC_DRAW);
        }
        gl.bind_vertex_array(None);
    }

    /// Draw one `Material::Shape` command with the shape program, then put
    /// the main program back.
    fn draw(&self, gl: &Gl, main_program: &WebGlProgram, w: f32, h: f32, cmd: &DrawCmd) {
        gl.use_program(Some(&self.program));
        gl.uniform2f(self.uloc_resolution.as_ref(), w, h);
        gl.bind_vertex_array(Some(&self.vao));
        gl.draw_elements_with_i32(
            Gl::TRIANGLES,
            cmd.count as i32,
            Gl::UNSIGNED_INT,
            (cmd.start * 4) as i32,
        );
        gl.bind_vertex_array(None);
        gl.use_program(Some(main_program));
    }
}

impl Renderer {
    pub fn new(canvas: &HtmlCanvasElement, width: f32, height: f32) -> Result<Self, JsValue> {
        let gl: Gl = canvas
            .get_context("webgl2")?
            .ok_or_else(|| JsValue::from_str("WebGL2 not supported"))?
            .dyn_into()?;

        let (program, vbos, ibos) = create_gpu_resources(&gl)?;
        let (inst_program, inst_attr_vbo, unit_quad_vbo, unit_quad_ibo, inst_vao) =
            create_instanced_resources(&gl)?;

        let shape = ShapeGpu::new(&gl)?;
        gl.use_program(Some(&program));
        gl.enable(Gl::BLEND);
        gl.blend_func(Gl::SRC_ALPHA, Gl::ONE_MINUS_SRC_ALPHA);

        // Create the initial texture for page 0.
        let tex = create_atlas_texture(&gl)?;
        let atlas_textures = vec![tex];
        let icon_texture = gl
            .create_texture()
            .ok_or_else(|| JsValue::from_str("no icon texture"))?;

        let mut renderer = Self {
            gl,
            program,
            vbos,
            ibos,
            write_slot: 0,
            atlas: TextAtlas::new(1024, 1024),
            atlas_textures,
            icon_atlas: IconAtlas::new(),
            icon_texture,
            width,
            height,
            context_valid: true,
            // Populated immediately below by `cache_locations()`.
            uloc_resolution: None,
            uloc_material: None,
            uloc_text_atlas: None,
            uloc_icon_atlas: None,
            aloc_pos: 0,
            aloc_uv: 0,
            aloc_color: 0,
            aloc_flags: 0,
            vertex_shadow: VertexShadow::default(),
            ibo_capacity_indices: [0; 2],
            inst_program,
            inst_attr_vbo,
            unit_quad_vbo,
            unit_quad_ibo,
            inst_vao,
            inst_uloc_resolution: None,
            inst_aloc_local_pos: 0,
            inst_aloc_inst_rect: 0,
            inst_aloc_inst_color: 0,
            shape,
        };
        renderer.cache_locations();
        renderer.init_atlas_textures();
        renderer.resize(width, height);
        Ok(renderer)
    }

    /// Mark the context as lost. Called from JS when the `webglcontextlost`
    /// event fires. While the context is lost, `render()` is a no-op.
    pub fn notify_context_lost(&mut self) {
        self.context_valid = false;
    }

    /// Recreate all GPU resources after a WebGL context restoration.
    ///
    /// The GL context object itself survives context loss (the browser resets
    /// its internal state but the JS/Rust wrapper remains valid), so we only
    /// need to recreate shaders, programs, buffers, textures, and re-upload
    /// the glyph atlas.
    pub fn reinitialize(&mut self) -> Result<(), JsValue> {
        let (program, vbos, ibos) = create_gpu_resources(&self.gl)?;
        let (inst_program, inst_attr_vbo, unit_quad_vbo, unit_quad_ibo, inst_vao) =
            create_instanced_resources(&self.gl)?;

        self.program = program;
        self.vbos = vbos;
        self.ibos = ibos;
        self.write_slot = 0;
        self.inst_program = inst_program;
        self.inst_attr_vbo = inst_attr_vbo;
        self.unit_quad_vbo = unit_quad_vbo;
        self.unit_quad_ibo = unit_quad_ibo;
        self.inst_vao = inst_vao;
        self.shape = ShapeGpu::new(&self.gl)?;

        // Recreate textures for all atlas pages.
        self.atlas_textures.clear();
        for _ in 0..self.atlas.page_count() {
            let tex = create_atlas_texture(&self.gl)?;
            self.atlas_textures.push(tex);
        }
        self.icon_texture = self
            .gl
            .create_texture()
            .ok_or_else(|| JsValue::from_str("no icon texture"))?;

        self.gl.use_program(Some(&self.program));
        self.gl.enable(Gl::BLEND);
        self.gl.blend_func(Gl::SRC_ALPHA, Gl::ONE_MINUS_SRC_ALPHA);

        // Re-cache locations for the freshly linked program.
        self.cache_locations();

        // The atlas pixel data in CPU memory is still valid; mark it dirty so
        // the full texture is re-uploaded on the next frame.
        self.atlas.invalidate_gpu_cache();
        self.icon_atlas.invalidate_gpu_cache();
        self.init_atlas_textures();
        self.resize(self.width, self.height);

        // New GPU buffers have no allocated capacity yet.
        self.vertex_shadow.reset();
        self.ibo_capacity_indices = [0; 2];

        self.context_valid = true;
        Ok(())
    }

    /// Query and store all uniform/attribute locations for the current program.
    ///
    /// Must be called once after every `link_program` (at construction and
    /// after context restoration). All per-frame code must use the cached
    /// values stored on `self` — never call `get_uniform_location` or
    /// `get_attrib_location` on the hot path.
    fn cache_locations(&mut self) {
        let gl = &self.gl;
        let prog = &self.program;

        self.uloc_resolution = gl.get_uniform_location(prog, "u_resolution");
        self.uloc_material = gl.get_uniform_location(prog, "u_material");
        self.uloc_text_atlas = gl.get_uniform_location(prog, "u_text_atlas");
        self.uloc_icon_atlas = gl.get_uniform_location(prog, "u_icon_atlas");

        self.aloc_pos = gl.get_attrib_location(prog, "a_pos") as u32;
        self.aloc_uv = gl.get_attrib_location(prog, "a_uv") as u32;
        self.aloc_color = gl.get_attrib_location(prog, "a_color") as u32;
        self.aloc_flags = gl.get_attrib_location(prog, "a_flags") as u32;

        // Instanced program locations.
        let inst_prog = &self.inst_program;
        self.inst_uloc_resolution = gl.get_uniform_location(inst_prog, "u_resolution");
        self.inst_aloc_local_pos = gl.get_attrib_location(inst_prog, "a_local_pos") as u32;
        self.inst_aloc_inst_rect = gl.get_attrib_location(inst_prog, "a_inst_rect") as u32;
        self.inst_aloc_inst_color = gl.get_attrib_location(inst_prog, "a_inst_color") as u32;
    }

    pub fn resize(&mut self, width: f32, height: f32) {
        self.width = width;
        self.height = height;
        self.gl.viewport(0, 0, width as i32, height as i32);
    }

    pub fn set_font_bytes(&mut self, bytes: Vec<u8>) {
        self.atlas.set_font_bytes(bytes);
        // Font changed — reset to one texture for the single page.
        self.atlas_textures.clear();
        if let Ok(tex) = create_atlas_texture(&self.gl) {
            self.atlas_textures.push(tex);
        }
        self.init_atlas_textures();
    }

    pub fn add_fallback_font(&mut self, bytes: Vec<u8>) {
        self.atlas.add_fallback_font(bytes);
    }

    /// Returns a mutable reference to the text atlas so that callers can
    /// pre-rasterize glyphs during the layout pass (before rendering).
    /// The font registry the atlas shapes with.
    pub fn registry(&self) -> std::rc::Rc<std::cell::RefCell<crate::fonts::FontRegistry>> {
        self.atlas.registry()
    }

    pub fn atlas_mut(&mut self) -> &mut TextAtlas {
        &mut self.atlas
    }

    /// Returns a mutable reference to the icon atlas for loading icon packs.
    pub fn icon_atlas_mut(&mut self) -> &mut IconAtlas {
        &mut self.icon_atlas
    }

    /// Returns a reference to the icon atlas (for reading the icon pack).
    #[allow(dead_code)] // Read-only twin of `icon_atlas_mut`, kept for callers that only inspect.
    pub fn icon_atlas(&self) -> &IconAtlas {
        &self.icon_atlas
    }

    /// Render a fully-resolved batch. All text runs must have already been
    /// converted to quads (via [`resolve_text_runs`]) before calling this
    /// method — the renderer only performs GPU upload and draw dispatch.
    #[allow(dead_code)] // The full-redraw path. The runtime calls `render_with_dirty`.
    pub fn render(&mut self, batch: &Batch) -> Result<(), JsValue> {
        self.render_with_dirty(batch, None)
    }

    /// Render a fully-resolved batch.
    ///
    /// Only the vertex floats that differ from what the target slot already holds are
    /// re-uploaded (`gl.bufferSubData()`), so the GPU buffer always equals a full upload.
    /// `dirty` is accepted for API compatibility and is not consulted: `Ui::end_frame`
    /// resets the tracker before the renderer runs, so it cannot say what changed.
    pub fn render_with_dirty(
        &mut self,
        batch: &Batch,
        dirty: Option<&DirtyTracker>,
    ) -> Result<(), JsValue> {
        let _ = dirty;
        if !self.context_valid {
            return Ok(());
        }
        self.sync_atlas_textures()?;
        self.upload_atlas_if_needed();
        self.upload_icon_atlas_if_needed();
        self.draw_batch(batch)
    }

    /// Ensure we have GPU textures for all atlas pages.
    fn sync_atlas_textures(&mut self) -> Result<(), JsValue> {
        while self.atlas_textures.len() < self.atlas.page_count() {
            let tex = create_atlas_texture(&self.gl)?;
            let page_idx = self.atlas_textures.len();
            let (pw, ph) = self.atlas.page_dimensions();

            // Initialize the new texture with the page's pixel data.
            self.gl.bind_texture(Gl::TEXTURE_2D, Some(&tex));
            self.gl
                .tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MIN_FILTER, Gl::LINEAR as i32);
            self.gl
                .tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MAG_FILTER, Gl::LINEAR as i32);
            self.gl
                .tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_S, Gl::CLAMP_TO_EDGE as i32);
            self.gl
                .tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_T, Gl::CLAMP_TO_EDGE as i32);
            let data = self.atlas.page_pixels(page_idx);
            self.gl
                .tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                    Gl::TEXTURE_2D,
                    0,
                    Gl::R8 as i32,
                    pw as i32,
                    ph as i32,
                    0,
                    Gl::RED,
                    Gl::UNSIGNED_BYTE,
                    Some(data),
                )
                .ok();

            self.atlas_textures.push(tex);
        }
        Ok(())
    }

    /// Initialize all atlas textures (used at creation and after context restore).
    fn init_atlas_textures(&mut self) {
        let gl = &self.gl;
        let (pw, ph) = self.atlas.page_dimensions();
        for (i, tex) in self.atlas_textures.iter().enumerate() {
            gl.bind_texture(Gl::TEXTURE_2D, Some(tex));
            gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MIN_FILTER, Gl::LINEAR as i32);
            gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MAG_FILTER, Gl::LINEAR as i32);
            gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_S, Gl::CLAMP_TO_EDGE as i32);
            gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_T, Gl::CLAMP_TO_EDGE as i32);
            let data = self.atlas.page_pixels(i);
            gl.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
                Gl::TEXTURE_2D,
                0,
                Gl::R8 as i32,
                pw as i32,
                ph as i32,
                0,
                Gl::RED,
                Gl::UNSIGNED_BYTE,
                Some(data),
            )
            .ok();
        }
        self.atlas.mark_clean();
    }

    fn upload_atlas_if_needed(&mut self) {
        if !self.atlas.is_dirty() {
            return;
        }
        let gl = &self.gl;
        let (pw, ph) = self.atlas.page_dimensions();
        for (i, data) in self.atlas.dirty_pages() {
            if let Some(tex) = self.atlas_textures.get(i) {
                gl.bind_texture(Gl::TEXTURE_2D, Some(tex));
                gl.tex_sub_image_2d_with_i32_and_i32_and_u32_and_type_and_opt_u8_array(
                    Gl::TEXTURE_2D,
                    0,
                    0,
                    0,
                    pw as i32,
                    ph as i32,
                    Gl::RED,
                    Gl::UNSIGNED_BYTE,
                    Some(data),
                )
                .ok();
            }
        }
        self.atlas.mark_clean();
    }

    fn upload_icon_atlas_if_needed(&mut self) {
        if !self.icon_atlas.is_dirty() || !self.icon_atlas.is_loaded() {
            return;
        }
        let gl = &self.gl;
        gl.active_texture(Gl::TEXTURE1);
        gl.bind_texture(Gl::TEXTURE_2D, Some(&self.icon_texture));
        gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MIN_FILTER, Gl::LINEAR as i32);
        gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_MAG_FILTER, Gl::LINEAR as i32);
        gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_S, Gl::CLAMP_TO_EDGE as i32);
        gl.tex_parameteri(Gl::TEXTURE_2D, Gl::TEXTURE_WRAP_T, Gl::CLAMP_TO_EDGE as i32);
        let data = self.icon_atlas.pixels();
        let width = self.icon_atlas.width() as i32;
        let height = self.icon_atlas.height() as i32;
        gl.tex_image_2d_with_i32_and_i32_and_i32_and_format_and_type_and_opt_u8_array(
            Gl::TEXTURE_2D,
            0,
            Gl::RGBA as i32,
            width,
            height,
            0,
            Gl::RGBA,
            Gl::UNSIGNED_BYTE,
            Some(data),
        )
        .ok();
        gl.active_texture(Gl::TEXTURE0);
        self.icon_atlas.mark_clean();
    }

    fn bind_icon_texture(&self) {
        let gl = &self.gl;
        gl.active_texture(Gl::TEXTURE1);
        gl.bind_texture(Gl::TEXTURE_2D, Some(&self.icon_texture));
        gl.uniform1i(self.uloc_material.as_ref(), 2);
        gl.uniform1i(self.uloc_icon_atlas.as_ref(), 1);
    }

    fn draw_batch(&mut self, batch: &Batch) -> Result<(), JsValue> {
        // Advance write slot: alternate between 0 and 1 each frame.
        // The GPU reads from the previously submitted slot while the CPU
        // writes into the current slot — the two never alias.
        self.write_slot = 1 - self.write_slot;
        let slot = self.write_slot;

        let gl = &self.gl;
        gl.use_program(Some(&self.program));

        gl.uniform2f(self.uloc_resolution.as_ref(), self.width, self.height);

        // --- Vertex buffer upload ---
        // Pack the batch, then upload only what differs from what this slot's GPU
        // buffer already holds (see `vertex_upload`). The UI's dirty tracker is not
        // consulted: `Ui::end_frame` has already reset it, and clean widgets can move.
        let vertex_data = pack_vertices(&batch.vertices);
        let total_indices = batch.indices.len();
        let plan = self.vertex_shadow.plan(slot, &vertex_data);
        let ibo_fits = total_indices <= self.ibo_capacity_indices[slot];

        let gl = &self.gl;
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbos[slot]));
        gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&self.ibos[slot]));

        match plan {
            UploadPlan::Full => unsafe {
                let vert_array = js_sys::Float32Array::view(&vertex_data);
                gl.buffer_data_with_array_buffer_view(
                    Gl::ARRAY_BUFFER,
                    &vert_array,
                    Gl::DYNAMIC_DRAW,
                );
            },
            UploadPlan::Ranges(ranges) => {
                for r in ranges {
                    unsafe {
                        let sub = js_sys::Float32Array::view(&vertex_data[r.clone()]);
                        gl.buffer_sub_data_with_i32_and_array_buffer_view(
                            Gl::ARRAY_BUFFER,
                            (r.start * 4) as i32,
                            &sub,
                        );
                    }
                }
            }
        }

        // Indices are rebased every frame, so they are always uploaded whole.
        unsafe {
            let idx_array = js_sys::Uint32Array::view(&batch.indices);
            if ibo_fits {
                gl.buffer_sub_data_with_i32_and_array_buffer_view(
                    Gl::ELEMENT_ARRAY_BUFFER,
                    0,
                    &idx_array,
                );
            } else {
                gl.buffer_data_with_array_buffer_view(
                    Gl::ELEMENT_ARRAY_BUFFER,
                    &idx_array,
                    Gl::DYNAMIC_DRAW,
                );
                self.ibo_capacity_indices[slot] = total_indices;
            }
        }

        {
            // Scoped borrow of self.gl so it's dropped before the command
            // loop, which may call self.draw_instanced_solid (a &mut self
            // method).
            let gl = &self.gl;
            let stride = 9 * 4;
            gl.enable_vertex_attrib_array(self.aloc_pos);
            gl.vertex_attrib_pointer_with_i32(self.aloc_pos, 2, Gl::FLOAT, false, stride, 0);

            gl.enable_vertex_attrib_array(self.aloc_uv);
            gl.vertex_attrib_pointer_with_i32(self.aloc_uv, 2, Gl::FLOAT, false, stride, 2 * 4);

            gl.enable_vertex_attrib_array(self.aloc_color);
            gl.vertex_attrib_pointer_with_i32(self.aloc_color, 4, Gl::FLOAT, false, stride, 4 * 4);

            gl.enable_vertex_attrib_array(self.aloc_flags);
            gl.vertex_attrib_pointer_with_i32(self.aloc_flags, 1, Gl::FLOAT, false, stride, 8 * 4);

            gl.clear_color(0.97, 0.97, 0.96, 1.0);
            gl.clear(Gl::COLOR_BUFFER_BIT);

            // Shape buffers live in their own VAO. Upload them once per frame.
            self.shape.upload(gl, batch);
            // The upload leaves the shape VBO bound; restore the main one.
            gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbos[slot]));
        }

        // Minimum number of quads (each quad = 6 indices) in a solid DrawCmd
        // before switching to the instanced path.
        const INSTANCED_THRESHOLD_QUADS: u32 = 4;

        // Pre-collect commands to avoid borrow issues inside the loop.
        let commands: Vec<_> = batch.commands.to_vec();
        let vertices = batch.vertices.clone();
        let indices = batch.indices.clone();

        for cmd in &commands {
            // Solid commands with enough quads and no clip use instanced drawing.
            if cmd.material == Material::Solid
                && cmd.clip.is_none()
                && cmd.count >= INSTANCED_THRESHOLD_QUADS * 6
            {
                // An unclipped draw must not inherit the previous command's scissor.
                self.gl.disable(Gl::SCISSOR_TEST);
                self.draw_instanced_solid(cmd, &vertices, &indices);
                // Restore main program and double-buffered VBO/IBO bindings after instanced draw.
                let gl = &self.gl;
                gl.use_program(Some(&self.program));
                gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.vbos[slot]));
                gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&self.ibos[slot]));
                continue;
            }

            if cmd.material == Material::Shape {
                let gl = &self.gl;
                if let Some(clip) = cmd.clip {
                    gl.enable(Gl::SCISSOR_TEST);
                    gl.scissor(
                        clip.x as i32,
                        (self.height - clip.y - clip.h) as i32,
                        clip.w as i32,
                        clip.h as i32,
                    );
                } else {
                    gl.disable(Gl::SCISSOR_TEST);
                }
                self.shape
                    .draw(gl, &self.program, self.width, self.height, cmd);
                continue;
            }

            {
                let gl = &self.gl;
                match cmd.material {
                    Material::TextAtlas => {}
                    Material::IconAtlas => {}
                    _ => {}
                }
                if let Some(clip) = cmd.clip {
                    gl.enable(Gl::SCISSOR_TEST);
                    gl.scissor(
                        clip.x as i32,
                        (self.height - clip.y - clip.h) as i32,
                        clip.w as i32,
                        clip.h as i32,
                    );
                } else {
                    gl.disable(Gl::SCISSOR_TEST);
                }
            }
            match cmd.material {
                Material::TextAtlas => self.bind_text_texture(0),
                Material::IconAtlas => self.bind_icon_texture(),
                Material::Solid => self.unbind_text_texture(),
                _ => self.unbind_text_texture(),
            }
            self.gl.draw_elements_with_i32(
                Gl::TRIANGLES,
                cmd.count as i32,
                Gl::UNSIGNED_INT,
                (cmd.start * 4) as i32,
            );
        }

        // Ensure scissor test is off after the loop.
        self.gl.disable(Gl::SCISSOR_TEST);

        Ok(())
    }

    /// Draw a solid DrawCmd using WebGL2 instanced rendering.
    ///
    /// Each group of 6 indices in the command maps to one quad.  The quad's
    /// position, size, and color are extracted from the vertex buffer and
    /// uploaded as per-instance attributes.  A unit quad (0..1 × 0..1) is
    /// then drawn `N` times — once per instance — with the instanced shader
    /// transforming each unit quad into the correct screen-space rect.
    ///
    /// This reduces the number of draw calls to 1 regardless of how many
    /// quads the command contains, and eliminates the per-vertex attribute
    /// fetches for the duplicated corner positions.
    fn draw_instanced_solid(
        &mut self,
        cmd: &ui_core::batch::DrawCmd,
        vertices: &[ui_core::batch::Vertex],
        indices: &[u32],
    ) {
        // Decode per-quad rects + colors from the interleaved vertex buffer.
        // Each quad occupies 4 consecutive vertices (top-left, top-right,
        // bottom-right, bottom-left).  We reconstruct rect from TL + BR.
        let num_quads = (cmd.count / 6) as usize;
        let mut inst_data: Vec<f32> = Vec::with_capacity(num_quads * 8);

        // Walk the index buffer in groups of 6.
        let idx_start = cmd.start as usize;
        for q in 0..num_quads {
            let base_idx = idx_start + q * 6;
            if base_idx + 5 >= indices.len() {
                break;
            }
            // Indices for this quad: [v0, v1, v2, v0, v2, v3]
            let i0 = indices[base_idx] as usize;
            let i2 = indices[base_idx + 2] as usize;
            if i0 >= vertices.len() || i2 >= vertices.len() {
                break;
            }
            let tl = &vertices[i0]; // top-left
            let br = &vertices[i2]; // bottom-right
            let x = tl.pos.x;
            let y = tl.pos.y;
            let w = br.pos.x - tl.pos.x;
            let h = br.pos.y - tl.pos.y;
            inst_data.push(x);
            inst_data.push(y);
            inst_data.push(w);
            inst_data.push(h);
            inst_data.push(tl.color.r);
            inst_data.push(tl.color.g);
            inst_data.push(tl.color.b);
            inst_data.push(tl.color.a);
        }

        let actual_quads = inst_data.len() / 8;
        if actual_quads == 0 {
            return;
        }

        let gl = &self.gl;
        gl.disable(Gl::SCISSOR_TEST);

        // Upload per-instance data.
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.inst_attr_vbo));
        unsafe {
            let arr = js_sys::Float32Array::view(&inst_data);
            gl.buffer_data_with_array_buffer_view(Gl::ARRAY_BUFFER, &arr, Gl::DYNAMIC_DRAW);
        }

        // All attribute state below lands in the instanced VAO, not the default one.
        gl.bind_vertex_array(Some(&self.inst_vao));

        // Switch to the instanced program.
        gl.use_program(Some(&self.inst_program));
        gl.uniform2f(self.inst_uloc_resolution.as_ref(), self.width, self.height);

        // Bind unit quad geometry (vertex positions).
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.unit_quad_vbo));
        gl.enable_vertex_attrib_array(self.inst_aloc_local_pos);
        gl.vertex_attrib_pointer_with_i32(
            self.inst_aloc_local_pos,
            2, // components (x, y)
            Gl::FLOAT,
            false,
            2 * 4, // stride: 2 floats
            0,
        );
        gl.vertex_attrib_divisor(self.inst_aloc_local_pos, 0); // per-vertex

        // Bind per-instance attribute buffer.
        gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&self.inst_attr_vbo));
        let inst_stride = 8 * 4; // 8 floats × 4 bytes

        // a_inst_rect: x, y, w, h (4 floats at offset 0).
        gl.enable_vertex_attrib_array(self.inst_aloc_inst_rect);
        gl.vertex_attrib_pointer_with_i32(
            self.inst_aloc_inst_rect,
            4,
            Gl::FLOAT,
            false,
            inst_stride,
            0,
        );
        gl.vertex_attrib_divisor(self.inst_aloc_inst_rect, 1); // per-instance

        // a_inst_color: r, g, b, a (4 floats at offset 16).
        gl.enable_vertex_attrib_array(self.inst_aloc_inst_color);
        gl.vertex_attrib_pointer_with_i32(
            self.inst_aloc_inst_color,
            4,
            Gl::FLOAT,
            false,
            inst_stride,
            4 * 4,
        );
        gl.vertex_attrib_divisor(self.inst_aloc_inst_color, 1); // per-instance

        // Bind unit quad index buffer and draw.
        gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&self.unit_quad_ibo));
        gl.draw_elements_instanced_with_i32(
            Gl::TRIANGLES,
            6,                  // indices per instance (unit quad)
            Gl::UNSIGNED_SHORT, // unit_quad_ibo uses u16
            0,
            actual_quads as i32,
        );

        // Back to the default VAO, which still holds the main program's attribute
        // pointers, and restore the main program for the non-instanced draws.
        gl.bind_vertex_array(None);
        gl.use_program(Some(&self.program));
    }

    fn bind_text_texture(&self, page_idx: usize) {
        let gl = &self.gl;
        gl.active_texture(Gl::TEXTURE0);
        if let Some(tex) = self.atlas_textures.get(page_idx) {
            gl.bind_texture(Gl::TEXTURE_2D, Some(tex));
        }
        gl.uniform1i(self.uloc_material.as_ref(), 1);
        gl.uniform1i(self.uloc_text_atlas.as_ref(), 0);
    }

    fn unbind_text_texture(&self) {
        let gl = &self.gl;
        gl.active_texture(Gl::TEXTURE0);
        gl.bind_texture(Gl::TEXTURE_2D, None);
        gl.uniform1i(self.uloc_material.as_ref(), 0);
    }
}

/// Convert text runs into vertex quads, rasterizing any missing glyphs into
/// the atlas. This should be called **after** the layout pass and **before**
/// [`Renderer::render`] so that the renderer receives an immutable, complete
/// batch and the atlas texture upload happens only once per frame.
pub fn resolve_text_runs(batch: &mut Batch, atlas: &mut TextAtlas) {
    // First pass: shape every run and rasterize its glyphs, so the second pass only reads the
    // atlas. The atlas keeps the shaped lines, so the second pass does not shape again.
    for run in &batch.text_runs {
        atlas.shape_lines(&run.text, &run.style, run.font_size);
    }

    // Second pass: emit quads using the now-populated atlas. The batch orders them: the text of the base layer, then
    // the overlay layer (an open dropdown panel) with its own text on top.
    batch.emit_text_runs(|run| {
        let lines = atlas.shape_lines(&run.text, &run.style, run.font_size);
        let mut quads = Vec::new();
        let font_size = run.font_size;
        let line_height = font_size * 1.4;
        let mut y = run.rect.y + run.rect.h * 0.7;
        for line in lines.iter() {
            for placed in &line.glyphs {
                // Glyph is guaranteed to be cached from the first pass.
                let glyph = match atlas.get_cached_placed(placed, font_size) {
                    Some(g) => g.clone(),
                    None => atlas.ensure_placed(placed, font_size),
                };
                // The glyph's `ymin` is the bitmap bottom measured UP from the baseline, while
                // `y` grows DOWN the screen. The bitmap bottom is therefore `y - ymin`, so the
                // top is `y - ymin - height`. Adding `ymin` raised descenders and dropped
                // punctuation such as '-' below its font position. The origin is snapped to
                // whole pixels so thin strokes (underscore, i, l) land on texel centres and
                // are not smeared across two pixels by the linear atlas filter.
                let rect = Rect::new(
                    (run.rect.x + placed.x + glyph.bearing.x).round(),
                    (y - placed.y - glyph.size.y - glyph.bearing.y).round(),
                    glyph.size.x,
                    glyph.size.y,
                );
                quads.push((
                    Quad {
                        rect,
                        uv: glyph.uv,
                        color: run.color,
                        flags: 1,
                    },
                    Material::TextAtlas,
                    run.clip,
                ));
            }
            y += line_height;
        }
        quads
    });
}

/// Create GPU resources (shader program, VBO, IBO) — but not atlas textures,
/// since those are managed separately per page.
///
/// This is called both at initial construction and after context restoration.
/// Create the main shader program plus two VBO/IBO pairs for double-buffering.
///
/// Returns (program, [vbo_a, vbo_b], [ibo_a, ibo_b]).
fn create_gpu_resources(
    gl: &Gl,
) -> Result<(WebGlProgram, [WebGlBuffer; 2], [WebGlBuffer; 2]), JsValue> {
    let program = link_program(gl, VERT_SHADER, FRAG_SHADER)?;
    let vbo_a = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no vbo_a"))?;
    let vbo_b = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no vbo_b"))?;
    let ibo_a = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no ibo_a"))?;
    let ibo_b = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no ibo_b"))?;
    Ok((program, [vbo_a, vbo_b], [ibo_a, ibo_b]))
}

/// Create GPU resources for the instanced solid-quad rendering path.
///
/// Returns (inst_program, inst_attr_vbo, unit_quad_vbo, unit_quad_ibo, inst_vao).
/// The unit quad buffers are uploaded immediately (static geometry).
fn create_instanced_resources(
    gl: &Gl,
) -> Result<
    (
        WebGlProgram,
        WebGlBuffer,
        WebGlBuffer,
        WebGlBuffer,
        WebGlVertexArrayObject,
    ),
    JsValue,
> {
    let inst_program = link_program(gl, INST_VERT_SHADER, INST_FRAG_SHADER)?;

    // Per-instance attribute buffer — initially empty, grown each frame.
    let inst_attr_vbo = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no inst_attr_vbo"))?;

    // Unit quad: four corners of a [0,1]×[0,1] quad.
    // Layout: x, y (2 floats per vertex, 4 vertices = 8 floats total).
    let unit_quad_vbo = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no unit_quad_vbo"))?;
    gl.bind_buffer(Gl::ARRAY_BUFFER, Some(&unit_quad_vbo));
    let unit_vertices: [f32; 8] = [
        0.0, 0.0, // top-left
        1.0, 0.0, // top-right
        1.0, 1.0, // bottom-right
        0.0, 1.0, // bottom-left
    ];
    unsafe {
        let arr = js_sys::Float32Array::view(&unit_vertices);
        gl.buffer_data_with_array_buffer_view(Gl::ARRAY_BUFFER, &arr, Gl::STATIC_DRAW);
    }

    // Unit quad indices: two triangles (0,1,2) and (0,2,3).
    let unit_quad_ibo = gl
        .create_buffer()
        .ok_or_else(|| JsValue::from_str("no unit_quad_ibo"))?;
    gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, Some(&unit_quad_ibo));
    let unit_indices: [u16; 6] = [0, 1, 2, 0, 2, 3];
    unsafe {
        let arr = js_sys::Uint16Array::view(&unit_indices);
        gl.buffer_data_with_array_buffer_view(Gl::ELEMENT_ARRAY_BUFFER, &arr, Gl::STATIC_DRAW);
    }

    gl.bind_buffer(Gl::ARRAY_BUFFER, None);
    gl.bind_buffer(Gl::ELEMENT_ARRAY_BUFFER, None);
    let inst_vao = gl
        .create_vertex_array()
        .ok_or_else(|| JsValue::from_str("no inst_vao"))?;

    Ok((
        inst_program,
        inst_attr_vbo,
        unit_quad_vbo,
        unit_quad_ibo,
        inst_vao,
    ))
}

/// Create a single atlas texture with standard parameters.
fn create_atlas_texture(gl: &Gl) -> Result<WebGlTexture, JsValue> {
    gl.create_texture()
        .ok_or_else(|| JsValue::from_str("no texture"))
}

fn compile_shader(gl: &Gl, source: &str, shader_type: u32) -> Result<WebGlShader, JsValue> {
    let shader = gl
        .create_shader(shader_type)
        .ok_or_else(|| JsValue::from_str("unable to create shader"))?;
    gl.shader_source(&shader, source);
    gl.compile_shader(&shader);
    if gl
        .get_shader_parameter(&shader, Gl::COMPILE_STATUS)
        .as_bool()
        .unwrap_or(false)
    {
        Ok(shader)
    } else {
        Err(JsValue::from_str(
            &gl.get_shader_info_log(&shader).unwrap_or_default(),
        ))
    }
}

fn link_program(gl: &Gl, vert_src: &str, frag_src: &str) -> Result<WebGlProgram, JsValue> {
    let vert = compile_shader(gl, vert_src, Gl::VERTEX_SHADER)?;
    let frag = compile_shader(gl, frag_src, Gl::FRAGMENT_SHADER)?;
    let program = gl
        .create_program()
        .ok_or_else(|| JsValue::from_str("unable to create program"))?;
    gl.attach_shader(&program, &vert);
    gl.attach_shader(&program, &frag);
    gl.link_program(&program);
    if gl
        .get_program_parameter(&program, Gl::LINK_STATUS)
        .as_bool()
        .unwrap_or(false)
    {
        Ok(program)
    } else {
        Err(JsValue::from_str(
            &gl.get_program_info_log(&program).unwrap_or_default(),
        ))
    }
}

const VERT_SHADER: &str = r#"#version 300 es
in vec2 a_pos;
in vec2 a_uv;
in vec4 a_color;
in float a_flags;
uniform vec2 u_resolution;
out vec2 v_uv;
out vec4 v_color;
out float v_flags;
void main() {
  vec2 zeroToOne = a_pos / u_resolution;
  vec2 zeroToTwo = zeroToOne * 2.0;
  vec2 clipSpace = zeroToTwo - 1.0;
  gl_Position = vec4(clipSpace.x, -clipSpace.y, 0.0, 1.0);
  v_uv = a_uv;
  v_color = a_color;
  v_flags = a_flags;
}
"#;

const FRAG_SHADER: &str = r#"#version 300 es
precision mediump float;
in vec2 v_uv;
in vec4 v_color;
uniform sampler2D u_text_atlas;
uniform sampler2D u_icon_atlas;
uniform int u_material;
out vec4 fragColor;
void main() {
  if (u_material == 1) {
    float a = texture(u_text_atlas, v_uv).r;
    fragColor = vec4(v_color.rgb, v_color.a * a);
  } else if (u_material == 2) {
    vec4 tex = texture(u_icon_atlas, v_uv);
    fragColor = tex * v_color;
  } else {
    fragColor = v_color;
  }
}
"#;

/// Instanced vertex shader for solid quad rendering.
///
/// Per-vertex: `a_local_pos` — normalized position within the unit quad [0,1].
/// Per-instance: `a_inst_rect` — (x, y, w, h) in pixels; `a_inst_color` — RGBA.
///
/// The vertex shader scales the unit quad to the target rect, then converts
/// pixel coordinates to clip space exactly as the main shader does.
const INST_VERT_SHADER: &str = r#"#version 300 es
in vec2 a_local_pos;
in vec4 a_inst_rect;
in vec4 a_inst_color;
uniform vec2 u_resolution;
out vec4 v_color;
void main() {
  // Scale unit quad to the target pixel rect.
  vec2 pixel_pos = a_inst_rect.xy + a_local_pos * a_inst_rect.zw;
  vec2 clip = (pixel_pos / u_resolution) * 2.0 - 1.0;
  gl_Position = vec4(clip.x, -clip.y, 0.0, 1.0);
  v_color = a_inst_color;
}
"#;

/// Instanced fragment shader — outputs the per-instance solid color.
const INST_FRAG_SHADER: &str = r#"#version 300 es
precision mediump float;
in vec4 v_color;
out vec4 fragColor;
void main() {
  fragColor = v_color;
}
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::STROKE_GAMMA;
    use ui_core::batch::TextRun;
    use ui_core::types::Color;

    const FONT: &[u8] = include_bytes!("../../wham-test/assets/Fallback.ttf");
    const BASELINE: f32 = 10.0 + 30.0 * 0.7;

    /// One drawn glyph recovered from the batch: its character, its screen rect and the number
    /// of atlas texels under its uv rect whose raw coverage, before stroke darkening, is at
    /// least 64 of 255.
    struct Drawn {
        ch: char,
        rect: Rect,
        ink: usize,
        /// Highest coverage under the glyph's uv rect, 0 to 255.
        peak: u8,
        /// Screen rows of the first and last texel row holding ink, if any.
        ink_rows: Option<(f32, f32)>,
    }

    fn draw(text: &str, size: f32) -> Vec<Drawn> {
        draw_dropping(text, size, None)
    }

    /// Like `draw`, but blanks `dropped`'s atlas texels after the text resolves, as if the
    /// rasterizer had lost that glyph.
    fn draw_dropping(text: &str, size: f32, dropped: Option<char>) -> Vec<Drawn> {
        let mut atlas = TextAtlas::new(512, 512);
        atlas.set_font_bytes(FONT.to_vec());
        let mut batch = Batch::default();
        batch.text_runs.push(TextRun {
            style: Default::default(),
            rect: Rect::new(10.0, 10.0, 400.0, 30.0),
            text: text.to_string(),
            color: Color::rgba(0.0, 0.0, 0.0, 1.0),
            font_size: size,
            clip: None,
        });
        resolve_text_runs(&mut batch, &mut atlas);
        if let Some(ch) = dropped {
            atlas.drop_glyph_texels(ch, size);
        }
        let (pw, ph) = atlas.page_dimensions();
        let chars: Vec<char> = text.chars().filter(|c| *c != '\n').collect();
        let mut out = Vec::new();
        for (quad, ch) in chars.into_iter().enumerate() {
            // Glyphs without ink still push a quad, so walk the chars in step with the quads.
            let v = &batch.vertices[quad * 4..quad * 4 + 4];
            let rect = Rect::new(
                v[0].pos.x,
                v[0].pos.y,
                v[2].pos.x - v[0].pos.x,
                v[2].pos.y - v[0].pos.y,
            );
            let px = atlas.page_pixels(0);
            let x0 = (v[0].uv.x * pw as f32).round() as u32;
            let y0 = (v[0].uv.y * ph as f32).round() as u32;
            let x1 = (v[2].uv.x * pw as f32).round() as u32;
            let y1 = (v[2].uv.y * ph as f32).round() as u32;
            let mut ink = 0;
            let mut peak = 0u8;
            let mut ink_rows: Option<(f32, f32)> = None;
            // Ink is raw coverage of at least 64 as the rasterizer drew it, before stroke darkening
            // raised partial coverage along `STROKE_GAMMA`.
            let ink_floor = (255.0 * (64.0f32 / 255.0).powf(STROKE_GAMMA)).round() as u8;
            for y in y0..y1 {
                for x in x0..x1 {
                    let c = px[(y * pw + x) as usize];
                    peak = peak.max(c);
                    if c >= ink_floor {
                        ink += 1;
                        let row = rect.y + (y - y0) as f32;
                        ink_rows = Some(ink_rows.map_or((row, row), |(a, _)| (a, row)));
                    }
                }
            }
            out.push(Drawn {
                ch,
                rect,
                ink,
                peak,
                ink_rows,
            });
        }
        out
    }

    #[test]
    fn glyphs_share_one_baseline_at_14_and_16_px() {
        let font = crate::glyph::Font::from_bytes(FONT).unwrap();
        for size in [14.0f32, 16.0] {
            let text = "Priority group, Summary, Type-";
            for d in draw(text, size) {
                let m = font.metrics(d.ch, size);
                // Screen y grows down: a glyph's bottom edge is the baseline minus ymin.
                let expect = BASELINE - m.ymin as f32;
                assert!(
                    (d.rect.y + d.rect.h - expect).abs() <= 0.5,
                    "{:?} at {size}px: bottom {} expected {expect}",
                    d.ch,
                    d.rect.y + d.rect.h
                );
            }
            let drawn = draw("xyp-", size);
            let bottom = |c: char| {
                let d = drawn.iter().find(|d| d.ch == c).unwrap();
                d.rect.y + d.rect.h
            };
            assert!(bottom('y') > BASELINE, "descender must hang below baseline");
            assert!(bottom('p') > BASELINE);
            assert!((bottom('x') - BASELINE).abs() <= 0.5);
            let hyphen = drawn.iter().find(|d| d.ch == '-').unwrap();
            assert!(
                hyphen.rect.y + hyphen.rect.h < BASELINE,
                "hyphen sits above the baseline"
            );
        }
    }

    #[test]
    fn every_printable_ascii_glyph_has_visible_ink() {
        for size in [14.0f32, 16.0] {
            let all: String = (0x21u8..0x7f).map(|b| b as char).collect();
            for d in draw(&all, size) {
                assert!(
                    d.ink >= VISIBLE_INK,
                    "{:?} at {size}px has {} ink texels",
                    d.ch,
                    d.ink
                );
            }
            for d in draw("PO_1042_1 Family", size) {
                if d.ch == ' ' {
                    continue;
                }
                assert!(
                    d.ink >= VISIBLE_INK,
                    "{:?} at {size}px has {} ink texels",
                    d.ch,
                    d.ink
                );
                // The glyph must land inside the 30 px run rect, or it is clipped away.
                assert_eq!(d.rect.x.fract(), 0.0, "{:?} x must be pixel aligned", d.ch);
                assert_eq!(d.rect.y.fract(), 0.0, "{:?} y must be pixel aligned", d.ch);
                assert!(
                    d.rect.y >= 10.0 && d.rect.y + d.rect.h <= 40.0,
                    "{:?} outside run",
                    d.ch
                );
            }
        }
    }

    /// Fewest ink texels (coverage at least 64 of 255) a glyph needs to read as drawn. The
    /// thinnest ASCII ink, a one-row underscore or the dot of `i`, still spans three or more
    /// texels at 14 px, while a vanished glyph leaves none.
    const VISIBLE_INK: usize = 3;

    /// The characters of `text`, other than spaces, whose drawn ink is below `VISIBLE_INK`.
    fn invisible_glyphs(text: &str, size: f32, dropped: Option<char>) -> Vec<(char, usize)> {
        draw_dropping(text, size, dropped)
            .into_iter()
            .filter(|d| d.ch != ' ' && d.ink < VISIBLE_INK)
            .map(|d| (d.ch, d.ink))
            .collect()
    }

    /// The 14 Oct 2026 browser run drew `A_1_2` as `A 1 2` and `Family` as `Fam y`. Every
    /// character of that string must clear the visible-ink threshold at 14 px and 16 px.
    #[test]
    fn a_1_2_family_draws_every_glyph_with_visible_coverage() {
        for size in [14.0f32, 16.0] {
            assert_eq!(
                invisible_glyphs("A_1_2 Family", size, None),
                vec![],
                "at {size}px"
            );
        }
    }

    /// Defeat run: drop a glyph's texels from the atlas, and the coverage check names it.
    #[test]
    fn coverage_check_fails_when_a_glyph_is_dropped_from_the_atlas() {
        for size in [14.0f32, 16.0] {
            for ch in ['_', 'i', 'l', 'y'] {
                let invisible = invisible_glyphs("A_1_2 Family", size, Some(ch));
                assert!(
                    invisible.iter().any(|(c, ink)| *c == ch && *ink == 0),
                    "dropping {ch:?} at {size}px went unnoticed: {invisible:?}"
                );
            }
        }
    }

    /// The darkest stroke pixel of every glyph must reach the colour token. Coverage `c` blends
    /// the token over the background at `c / 255`, so a peak of 247 of 255 leaves the stroke
    /// 3% short: for text_muted (102,102,115) on white that is under 5 of 153 levels, a contrast
    /// change below 0.1:1. The tolerance is that 8-level (3%) shortfall.
    #[test]
    fn darkest_stroke_pixel_reaches_the_token_colour() {
        const TOLERANCE: u8 = 8;
        for size in [14.0f32, 16.0] {
            for d in draw("Priority group, Summary, Type-PO_1042_1 Family", size) {
                if d.ch == ' ' {
                    continue;
                }
                assert!(
                    d.peak >= 255 - TOLERANCE,
                    "{:?} at {size}px peaks at {} of 255",
                    d.ch,
                    d.peak
                );
            }
        }
    }

    /// WCAG relative luminance of an 8-bit sRGB triple.
    fn luminance(c: [f32; 3]) -> f32 {
        let lin = |v: f32| {
            let v = v / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    }

    fn contrast(a: [f32; 3], b: [f32; 3]) -> f32 {
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// Rasterize `text` at `size` through the atlas, blend `fg` over `bg` at each texel's
    /// coverage (`transform` rewrites the coverage first), and return the median contrast
    /// against `bg` of the darkest 30 percent of ink texels, or of all ink when `all_ink`. Ink is coverage of at least 32.
    fn median_ink_contrast(
        text: &str,
        size: f32,
        fg: [f32; 3],
        bg: [f32; 3],
        all_ink: bool,
        transform: impl Fn(u8) -> u8,
    ) -> f32 {
        let mut atlas = TextAtlas::new(512, 512);
        atlas.set_font_bytes(FONT.to_vec());
        let mut batch = Batch::default();
        batch.text_runs.push(TextRun {
            style: Default::default(),
            rect: Rect::new(10.0, 10.0, 600.0, 30.0),
            text: text.to_string(),
            color: Color::rgba(0.0, 0.0, 0.0, 1.0),
            font_size: size,
            clip: None,
        });
        resolve_text_runs(&mut batch, &mut atlas);
        let (pw, ph) = atlas.page_dimensions();
        let px = atlas.page_pixels(0);
        let mut ratios = Vec::new();
        for quad in 0..batch.vertices.len() / 4 {
            let v = &batch.vertices[quad * 4..quad * 4 + 4];
            let x0 = (v[0].uv.x * pw as f32).round() as u32;
            let y0 = (v[0].uv.y * ph as f32).round() as u32;
            let x1 = (v[2].uv.x * pw as f32).round() as u32;
            let y1 = (v[2].uv.y * ph as f32).round() as u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let c = transform(px[(y * pw + x) as usize]);
                    if c < 32 {
                        continue;
                    }
                    let a = c as f32 / 255.0;
                    let mix = [0, 1, 2].map(|i| bg[i] + (fg[i] - bg[i]) * a);
                    ratios.push(contrast(mix, bg));
                }
            }
        }
        assert!(!ratios.is_empty(), "no ink texels");
        ratios.sort_by(|a, b| b.partial_cmp(a).unwrap());
        let darkest = &ratios[..(ratios.len() * 3).div_ceil(10)];
        if all_ink {
            return ratios[ratios.len() / 2];
        }
        darkest[darkest.len() / 2]
    }

    const BODY: &str = "Priority group, Summary, Type-PO_1042_1 Family review queue";

    /// Default light theme text colours over both default backgrounds, as 8-bit triples.
    fn default_ink() -> [([f32; 3], [f32; 3], &'static str); 4] {
        let t = ui_core::theme::Theme::light();
        let rgb = |c: Color| [c.r * 255.0, c.g * 255.0, c.b * 255.0];
        [
            (rgb(t.colors.text), rgb(t.colors.surface), "text on surface"),
            (
                rgb(t.colors.text),
                rgb(t.colors.background),
                "text on background",
            ),
            (
                rgb(t.colors.text_muted),
                rgb(t.colors.surface),
                "muted on surface",
            ),
            (
                rgb(t.colors.text_muted),
                rgb(t.colors.background),
                "muted on background",
            ),
        ]
    }

    /// Rendered 14 px text must reach 3:1 median ink contrast, measured on the rasterized
    /// string and not on the token. Both statistics are held: the median of the darkest 30
    /// percent of ink (the stroke core) and the median of all ink (what the demo measured at
    /// 2.6:1 before stroke darkening).
    #[test]
    fn rendered_text_median_ink_contrast_is_at_least_3_to_1() {
        for (fg, bg, name) in default_ink() {
            let core = median_ink_contrast(BODY, 14.0, fg, bg, false, |c| c);
            let all = median_ink_contrast(BODY, 14.0, fg, bg, true, |c| c);
            println!("{name}: core {core:.2}:1, all ink {all:.2}:1");
            assert!(core >= 3.0, "{name}: stroke core {core:.2}:1");
            assert!(all >= 3.0, "{name}: all-ink median {all:.2}:1");
        }
    }

    /// Defeat run: with the stroke coverage halved the same measurement must fail.
    #[test]
    fn halved_stroke_coverage_fails_the_ink_contrast_gate() {
        for (fg, bg, name) in default_ink() {
            let all = median_ink_contrast(BODY, 14.0, fg, bg, true, |c| c / 2);
            println!("{name}: halved all ink {all:.2}:1");
            assert!(all < 3.0, "{name}: halved coverage still {all:.2}:1");
        }
    }

    /// Reads the drawn pixels, not the metrics: every letter without a descender ends its ink
    /// on one screen row, the descenders y, p and g hang as deep as the font draws them, and the
    /// hyphen's ink sits between that row and the top of the x-height.
    #[test]
    fn baseline_rows_match_in_the_drawn_pixels() {
        let font = crate::glyph::Font::from_bytes(FONT).unwrap();
        for size in [14.0f32, 16.0] {
            let drawn = draw("Priority group, Summary, Type-", size);
            let last_row = |d: &Drawn| d.ink_rows.expect("glyph has ink").1;
            let flat: Vec<&Drawn> = drawn
                .iter()
                .filter(|d| d.ch.is_ascii_alphabetic() && !"gpyQ".contains(d.ch))
                .collect();
            let baseline_row = last_row(flat[0]);
            for d in &flat {
                assert_eq!(
                    last_row(d),
                    baseline_row,
                    "{:?} at {size}px ends on row {} not the baseline row {baseline_row}",
                    d.ch,
                    last_row(d)
                );
            }
            for d in drawn.iter().filter(|d| "gpy".contains(d.ch)) {
                // The descender's ink must hang as deep as the font draws it.
                let depth = -font.metrics(d.ch, size).ymin as f32;
                assert!(
                    depth >= 2.0 && last_row(d) - baseline_row == depth,
                    "{:?} at {size}px ends on row {}, the font hangs it {depth} rows below {baseline_row}",
                    d.ch,
                    last_row(d)
                );
            }
            let x_top = drawn
                .iter()
                .filter(|d| "rou".contains(d.ch))
                .map(|d| d.ink_rows.unwrap().0)
                .fold(f32::MAX, f32::min);
            let hyphen = drawn.iter().find(|d| d.ch == '-').unwrap();
            let (top, bottom) = hyphen.ink_rows.expect("hyphen has ink");
            assert!(
                top > x_top && bottom < baseline_row,
                "hyphen at {size}px spans rows {top}..{bottom}, outside x-height {x_top}..{baseline_row}"
            );
        }
    }

    /// The accessibility tree names a label with exactly the characters the canvas draws: each
    /// text quad decodes back to its character through the atlas, in order.
    #[test]
    fn a11y_mirror_text_equals_drawn_text() {
        use ui_core::theme::Theme;
        use ui_core::ui::Ui;
        const TEXT: &str = "Priority group, Summary, Type-";
        let mut ui = Ui::new(800.0, 600.0, Theme::default_light());
        ui.begin_frame(vec![], 800.0, 600.0, 1.0, 0.0);
        ui.label(TEXT);
        let tree = ui.end_frame();
        fn names(n: &ui_core::A11yNode<ui_core::A11yRole>, out: &mut Vec<String>) {
            out.push(n.name.clone());
            n.children.iter().for_each(|c| names(c, out));
        }
        let mut mirrored = Vec::new();
        names(&tree.root, &mut mirrored);
        assert!(mirrored.iter().any(|n| n == TEXT), "mirror lacks {TEXT:?}");

        let mut batch = ui.take_batch();
        let run = batch.text_runs.iter().find(|r| r.text == TEXT).unwrap();
        let size = run.font_size;
        batch.text_runs.retain(|r| r.text == TEXT);
        batch.vertices.clear();
        batch.indices.clear();
        let mut atlas = TextAtlas::new(512, 512);
        atlas.set_font_bytes(FONT.to_vec());
        resolve_text_runs(&mut batch, &mut atlas);
        let alphabet: String = (0x20u8..0x7f).map(|b| b as char).collect();
        atlas.ensure_glyphs_cached(&alphabet, size);
        let drawn: String = batch
            .vertices
            .chunks(4)
            .map(|v| {
                let uv = Rect::new(
                    v[0].uv.x,
                    v[0].uv.y,
                    v[2].uv.x - v[0].uv.x,
                    v[2].uv.y - v[0].uv.y,
                );
                let hits: Vec<char> = alphabet
                    .chars()
                    .filter(|c| {
                        let g = atlas.peek_cached_glyph(*c, size).unwrap();
                        (g.uv.x - uv.x).abs() < 1e-6
                            && (g.uv.y - uv.y).abs() < 1e-6
                            && (g.uv.w - uv.w).abs() < 1e-6
                            && (g.uv.h - uv.h).abs() < 1e-6
                    })
                    .collect();
                // Inkless glyphs share an empty uv rect; in ASCII only the space draws no ink.
                if uv.w == 0.0 {
                    ' '
                } else {
                    assert_eq!(hits.len(), 1, "quad uv {uv:?} matches {hits:?}");
                    hits[0]
                }
            })
            .collect();
        assert_eq!(drawn, TEXT);
    }

    // ---- Font registry through the draw batch ------------------------------------------------

    mod registry_in_batch {
        use super::*;
        use crate::fonts::{FaceDescriptor, Shaping};
        use ui_core::batch::TextStyle;

        const VAR_WOFF2: &[u8] = include_bytes!("../../wham-font/tests/fonts/WhamTest-Var.woff2");
        const REGULAR: &[u8] = include_bytes!("../../wham-font/tests/fonts/WhamTest-Regular.ttf");
        const BOLD: &[u8] = include_bytes!("../../wham-font/tests/fonts/WhamTest-Bold.ttf");

        fn run(text: &str, y: f32, size: f32, style: TextStyle) -> TextRun {
            TextRun {
                style,
                rect: Rect::new(0.0, y, 600.0, 100.0),
                text: text.to_string(),
                color: Color::rgba(0.0, 0.0, 0.0, 1.0),
                font_size: size,
                clip: None,
            }
        }

        /// Left edge and width of every glyph quad in one text run's batch, in draw order.
        fn quads(atlas: &mut TextAtlas, runs: Vec<TextRun>) -> Vec<(f32, f32)> {
            let mut batch = Batch::default();
            batch.text_runs = runs;
            resolve_text_runs(&mut batch, atlas);
            (0..batch.vertices.len() / 4)
                .map(|q| {
                    let v = &batch.vertices[q * 4..q * 4 + 4];
                    (v[0].pos.x, v[2].pos.x - v[0].pos.x)
                })
                .collect()
        }

        fn atlas_with_variable_font() -> TextAtlas {
            let mut atlas = TextAtlas::new(512, 512);
            atlas
                .declare_face(FaceDescriptor::new("wham-var"), VAR_WOFF2.to_vec())
                .expect("the variable WOFF2 loads");
            atlas.set_default_family("wham-var");
            atlas
        }

        #[test]
        fn two_weights_of_a_variable_woff2_render_side_by_side() {
            let mut atlas = atlas_with_variable_font();
            let thin = TextStyle::default().weight(100);
            let heavy = TextStyle::default().weight(900);
            let q = quads(
                &mut atlas,
                vec![
                    run("BBB", 0.0, 100.0, thin.clone()),
                    run("BBB", 100.0, 100.0, heavy.clone()),
                ],
            );
            assert_eq!(q.len(), 6);
            let (thin_q, heavy_q) = (&q[..3], &q[3..]);
            // The pen moves by the measured advance of each weight: 50 px and 80 px.
            assert_eq!(thin_q[1].0 - thin_q[0].0, 50.0);
            assert_eq!(heavy_q[1].0 - heavy_q[0].0, 80.0);
            // Heavier glyphs have more ink.
            assert!(heavy_q[0].1 > thin_q[0].1, "{heavy_q:?} vs {thin_q:?}");
        }

        #[test]
        fn text_styles_select_family_weight_and_size() {
            let mut atlas = TextAtlas::new(512, 512);
            atlas
                .declare_face(FaceDescriptor::new("serif"), REGULAR.to_vec())
                .unwrap();
            atlas
                .declare_face(FaceDescriptor::new("serif").weight(700), BOLD.to_vec())
                .unwrap();
            atlas.set_default_family("serif");
            let pitch = |atlas: &mut TextAtlas, style: TextStyle, size: f32| {
                let q = quads(atlas, vec![run("BB", 0.0, size, style)]);
                q[1].0 - q[0].0
            };
            assert_eq!(pitch(&mut atlas, TextStyle::default(), 100.0), 60.0);
            assert_eq!(
                pitch(&mut atlas, TextStyle::default().weight(700), 100.0),
                70.0
            );
            assert_eq!(
                pitch(
                    &mut atlas,
                    TextStyle::default().family("serif").weight(700),
                    50.0
                ),
                35.0
            );
        }

        #[test]
        fn kerned_pair_draws_closer_than_an_unkerned_pair_of_equal_advance() {
            let mut atlas = TextAtlas::new(512, 512);
            atlas
                .declare_face(FaceDescriptor::new("t"), REGULAR.to_vec())
                .unwrap();
            atlas.set_default_family("t");
            let pitch = |atlas: &mut TextAtlas, text: &str| {
                let q = quads(atlas, vec![run(text, 0.0, 100.0, TextStyle::default())]);
                q[1].0 - q[0].0
            };
            // A and B advance the same, so AB shows the pen without kerning.
            assert_eq!(pitch(&mut atlas, "AB"), 60.0);
            assert_eq!(pitch(&mut atlas, "AV"), 48.0);
            // Defeat run: with shaping off the AV pair sits as wide as AB, so the test above fails.
            atlas.registry().borrow_mut().set_shaping(Shaping::Off);
            atlas.set_default_family("t");
            assert_eq!(pitch(&mut atlas, "AV"), 60.0);
        }

        #[test]
        fn the_fi_ligature_draws_one_quad() {
            let mut atlas = TextAtlas::new(512, 512);
            atlas
                .declare_face(FaceDescriptor::new("t"), REGULAR.to_vec())
                .unwrap();
            atlas.set_default_family("t");
            assert_eq!(
                quads(&mut atlas, vec![run("fi", 0.0, 50.0, TextStyle::default())]).len(),
                1
            );
        }
    }
}
