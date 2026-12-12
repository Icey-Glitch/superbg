use crate::image_cache::{collect_paths, destroy_textures, upload_textures, GpuTexture};
use anyhow::{anyhow, Context, Result};
use glow::HasContext;
use khronos_egl as egl;
use std::path::PathBuf;
use wayland_client::protocol::{
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_egl::WlEglSurface;
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

const VERT: &str = "attribute vec2 p;uniform vec2 s;varying vec2 u;void main(){gl_Position=vec4(p,0.,1.);u=(vec2(p.x*.5+.5,.5-p.y*.5)-.5)*s+.5;}";
const FRAG: &str = "precision mediump float;uniform sampler2D t;varying vec2 u;void main(){gl_FragColor=texture2D(t,u);}";

struct GlState {
    gl: glow::Context,
    program: glow::Program,
    vbo: glow::Buffer,
    u_scale: Option<glow::UniformLocation>,
    textures: Vec<GpuTexture>,
}

struct Renderer {
    egl: egl::Instance<egl::Static>,
    display: egl::Display,
    config: egl::Config,
    context: egl::Context,
    gl: Option<GlState>,
}

impl Renderer {
    fn new(conn: &Connection) -> Result<Self> {
        let egl = egl::Instance::new(egl::Static);
        let display = unsafe { egl.get_display(conn.backend().display_ptr() as egl::NativeDisplayType) }
            .ok_or_else(|| anyhow!("eglGetDisplay failed"))?;
        egl.initialize(display).context("eglInitialize")?;
        egl.bind_api(egl::OPENGL_ES_API).context("eglBindAPI")?;

        let config = egl
            .choose_first_config(
                display,
                &[
                    egl::SURFACE_TYPE, egl::WINDOW_BIT,
                    egl::RENDERABLE_TYPE, egl::OPENGL_ES2_BIT,
                    egl::RED_SIZE, 8,
                    egl::GREEN_SIZE, 8,
                    egl::BLUE_SIZE, 8,
                    egl::ALPHA_SIZE, 0,
                    egl::NONE,
                ],
            )?
            .ok_or_else(|| anyhow!("no EGL config"))?;

        let context = egl.create_context(
            display,
            config,
            None,
            &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE],
        )?;

        Ok(Self {
            egl,
            display,
            config,
            context,
            gl: None,
        })
    }

    fn ensure_gl(&mut self, paths: &[PathBuf]) -> Result<&mut GlState> {
        if self.gl.is_none() {
            let gl = unsafe {
                glow::Context::from_loader_function(|s| {
                    self.egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const _)
                })
            };
            let program = build_program(&gl)?;
            let vbo = unsafe {
                let verts: [f32; 6] = [-1.0, -1.0, 3.0, -1.0, -1.0, 3.0];
                let bytes = std::slice::from_raw_parts(verts.as_ptr() as *const u8, 24);
                let buf = gl.create_buffer().map_err(|e| anyhow!(e))?;
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(buf));
                gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
                buf
            };
            let u_scale = unsafe { gl.get_uniform_location(program, "s") };
            let textures = upload_textures(&gl, paths)?;
            self.gl = Some(GlState { gl, program, vbo, u_scale, textures });
        }
        Ok(self.gl.as_mut().unwrap())
    }

    fn create_surface(&self, wl: &WlSurface, w: u32, h: u32) -> Result<(WlEglSurface, egl::Surface)> {
        let wl_egl = WlEglSurface::new(wl.id(), w as i32, h as i32)
            .map_err(|e| anyhow!("WlEglSurface: {e:?}"))?;
        let egl_surf = unsafe {
            self.egl.create_window_surface(
                self.display,
                self.config,
                wl_egl.ptr() as egl::NativeWindowType,
                None,
            )
        }?;
        Ok((wl_egl, egl_surf))
    }

    fn draw(&mut self, surf: egl::Surface, pw: u32, ph: u32, idx: usize, paths: &[PathBuf]) -> Result<()> {
        self.egl.make_current(self.display, Some(surf), Some(surf), Some(self.context))?;
        let _ = self.egl.swap_interval(self.display, 0);
        let state = self.ensure_gl(paths)?;
        let Some(tex) = state.textures.get(idx) else {
            return Ok(());
        };

        let ia = tex.width as f32 / tex.height.max(1) as f32;
        let wa = pw as f32 / ph.max(1) as f32;
        let (sx, sy) = if ia > wa { (wa / ia, 1.0) } else { (1.0, ia / wa) };

        unsafe {
            state.gl.viewport(0, 0, pw as i32, ph as i32);
            state.gl.use_program(Some(state.program));
            state.gl.uniform_2_f32(state.u_scale.as_ref(), sx, sy);
            state.gl.bind_texture(glow::TEXTURE_2D, Some(tex.tex));
            state.gl.bind_buffer(glow::ARRAY_BUFFER, Some(state.vbo));
            state.gl.enable_vertex_attrib_array(0);
            state.gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
            state.gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        self.egl.swap_buffers(self.display, surf)?;
        Ok(())
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if let Some(gl) = self.gl.take() {
            destroy_textures(&gl.gl, gl.textures);
            unsafe {
                gl.gl.delete_buffer(gl.vbo);
                gl.gl.delete_program(gl.program);
            }
        }
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
    }
}

fn build_program(gl: &glow::Context) -> Result<glow::Program> {
    unsafe {
        let prog = gl.create_program().map_err(|e| anyhow!(e))?;
        for (kind, src) in [(glow::VERTEX_SHADER, VERT), (glow::FRAGMENT_SHADER, FRAG)] {
            let s = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
            gl.shader_source(s, src);
            gl.compile_shader(s);
            if !gl.get_shader_compile_status(s) {
                let err = gl.get_shader_info_log(s);
                gl.delete_shader(s);
                return Err(anyhow!(err));
            }
            gl.attach_shader(prog, s);
            gl.delete_shader(s);
        }
        gl.bind_attrib_location(prog, 0, "p");
        gl.link_program(prog);
        if !gl.get_program_link_status(prog) {
            return Err(anyhow!(gl.get_program_info_log(prog)));
        }
        Ok(prog)
    }
}

struct OutputEntry {
    name: u32,
    output: WlOutput,
    scale: u32,
    frac_120: Option<u32>,
    lw: u32,
    lh: u32,
    pw: u32,
    ph: u32,
    surface: Option<WlSurface>,
    layer_surface: Option<ZwlrLayerSurfaceV1>,
    viewport: Option<WpViewport>,
    frac_scale: Option<WpFractionalScaleV1>,
    wl_egl: Option<WlEglSurface>,
    egl_surface: Option<egl::Surface>,
}

impl OutputEntry {
    fn phys_size(&self) -> Option<(u32, u32)> {
        if self.lw == 0 || self.lh == 0 {
            return None;
        }
        if let Some(s) = self.frac_120 {
            Some((
                ((self.lw as u64 * s as u64 + 60) / 120).max(1) as u32,
                ((self.lh as u64 * s as u64 + 60) / 120).max(1) as u32,
            ))
        } else {
            Some(((self.lw * self.scale).max(1), (self.lh * self.scale).max(1)))
        }
    }
}

pub struct WaylandApp {
    pub dir: PathBuf,
    pub mode: String,
    pub paths: Vec<PathBuf>,
    pub current_idx: usize,

    compositor: Option<WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    renderer: Option<Renderer>,
    outputs: Vec<OutputEntry>,
}

impl WaylandApp {
    pub fn new(dir: PathBuf, mode: String, initial_idx: usize) -> Result<Self> {
        let paths = collect_paths(&dir, &mode)?;
        let current_idx = initial_idx % paths.len();
        Ok(Self {
            dir,
            mode,
            paths,
            current_idx,
            compositor: None,
            layer_shell: None,
            viewporter: None,
            frac_mgr: None,
            renderer: None,
            outputs: Vec::new(),
        })
    }

    pub fn init(&mut self, conn: &Connection, qh: &QueueHandle<Self>) -> Result<()> {
        self.renderer = Some(Renderer::new(conn)?);
        for i in 0..self.outputs.len() {
            self.ensure_surface(i, qh);
        }
        Ok(())
    }

    fn ensure_surface(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        if self.outputs[idx].surface.is_some() {
            return;
        }
        let (Some(comp), Some(shell)) = (&self.compositor, &self.layer_shell) else {
            return;
        };
        let out = &mut self.outputs[idx];
        let surf = comp.create_surface(qh, ());
        let ls = shell.get_layer_surface(&surf, Some(&out.output), Layer::Background, "superbg".into(), qh, out.name);
        ls.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        ls.set_exclusive_zone(-1);
        ls.set_size(0, 0);

        out.viewport = self.viewporter.as_ref().map(|v| v.get_viewport(&surf, qh, ()));
        out.frac_scale = self.frac_mgr.as_ref().map(|m| m.get_fractional_scale(&surf, qh, out.name));
        surf.commit();

        out.surface = Some(surf);
        out.layer_surface = Some(ls);
    }

    fn render_output(&mut self, idx: usize, qh: &QueueHandle<Self>) -> Result<()> {
        let Some((pw, ph)) = self.outputs[idx].phys_size() else {
            return Ok(());
        };
        let Some(renderer) = &mut self.renderer else {
            return Ok(());
        };

        let out = &mut self.outputs[idx];
        if out.egl_surface.is_none() {
            let Some(wl) = &out.surface else { return Ok(()); };
            let (wl_egl, egl_surf) = renderer.create_surface(wl, pw, ph)?;
            out.wl_egl = Some(wl_egl);
            out.egl_surface = Some(egl_surf);
            out.pw = pw;
            out.ph = ph;
        } else if out.pw != pw || out.ph != ph {
            if let Some(wl_egl) = &out.wl_egl {
                wl_egl.resize(pw as i32, ph as i32, 0, 0);
            }
            out.pw = pw;
            out.ph = ph;
        }

        if let (Some(vp), Some(surf)) = (&out.viewport, &out.surface) {
            vp.set_destination(out.lw as i32, out.lh as i32);
            if let Some(comp) = &self.compositor {
                let reg = comp.create_region(qh, ());
                reg.add(0, 0, out.lw as i32, out.lh as i32);
                surf.set_opaque_region(Some(&reg));
                reg.destroy();
            }
        }

        if let Some(surf) = out.egl_surface {
            renderer.draw(surf, pw, ph, self.current_idx, &self.paths)?;
        }
        Ok(())
    }

    pub fn set_index(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        if self.paths.is_empty() {
            return;
        }
        self.current_idx = idx % self.paths.len();
        for i in 0..self.outputs.len() {
            let _ = self.render_output(i, qh);
        }
    }

    pub fn set_mode(&mut self, mode: String, qh: &QueueHandle<Self>) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        let paths = collect_paths(&self.dir, &mode)?;
        if let (Some(renderer), Some(first_egl)) = (
            &mut self.renderer,
            self.outputs.iter().find_map(|o| o.egl_surface),
        ) {
            renderer.egl.make_current(renderer.display, Some(first_egl), Some(first_egl), Some(renderer.context))?;
            if let Some(gl_state) = &mut renderer.gl {
                let new_tex = upload_textures(&gl_state.gl, &paths)?;
                let old = std::mem::replace(&mut gl_state.textures, new_tex);
                destroy_textures(&gl_state.gl, old);
            }
        }
        self.mode = mode;
        self.paths = paths;
        self.current_idx %= self.paths.len();
        for i in 0..self.outputs.len() {
            let _ = self.render_output(i, qh);
        }
        Ok(())
    }

    fn destroy_output(&mut self, name: u32) {
        if let Some(pos) = self.outputs.iter().position(|o| o.name == name) {
            let out = self.outputs.remove(pos);
            if let (Some(r), Some(s)) = (&self.renderer, out.egl_surface) {
                let _ = r.egl.make_current(r.display, None, None, None);
                let _ = r.egl.destroy_surface(r.display, s);
            }
            drop(out.wl_egl);
            if let Some(fs) = out.frac_scale { fs.destroy(); }
            if let Some(vp) = out.viewport { vp.destroy(); }
            if let Some(ls) = out.layer_surface { ls.destroy(); }
            if let Some(s) = out.surface { s.destroy(); }
            out.output.release();
        }
    }
}

delegate_noop!(WaylandApp: ignore WlCompositor);
delegate_noop!(WaylandApp: ignore WlRegion);
delegate_noop!(WaylandApp: ignore WlSurface);
delegate_noop!(WaylandApp: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandApp: ignore WpViewporter);
delegate_noop!(WaylandApp: ignore WpViewport);
delegate_noop!(WaylandApp: ignore WpFractionalScaleManagerV1);

impl Dispatch<WlRegistry, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        reg: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "wl_compositor" => state.compositor = Some(reg.bind(name, version.min(6), qh, ())),
                "zwlr_layer_shell_v1" => state.layer_shell = Some(reg.bind(name, version.min(4), qh, ())),
                "wp_viewporter" => state.viewporter = Some(reg.bind(name, version.min(1), qh, ())),
                "wp_fractional_scale_manager_v1" => state.frac_mgr = Some(reg.bind(name, version.min(1), qh, ())),
                "wl_output" => {
                    let output = reg.bind(name, version.min(4), qh, name);
                    state.outputs.push(OutputEntry {
                        name,
                        output,
                        scale: 1,
                        frac_120: None,
                        lw: 0,
                        lh: 0,
                        pw: 0,
                        ph: 0,
                        surface: None,
                        layer_surface: None,
                        viewport: None,
                        frac_scale: None,
                        wl_egl: None,
                        egl_surface: None,
                    });
                    if state.renderer.is_some() {
                        let i = state.outputs.len() - 1;
                        state.ensure_surface(i, qh);
                    }
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => state.destroy_output(name),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, u32> for WaylandApp {
    fn event(state: &mut Self, _: &WlOutput, event: wl_output::Event, &name: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        let Some(i) = state.outputs.iter().position(|o| o.name == name) else { return; };
        match event {
            wl_output::Event::Scale { factor } => state.outputs[i].scale = factor.max(1) as u32,
            wl_output::Event::Done if state.outputs[i].frac_120.is_none() => {
                let _ = state.render_output(i, qh);
            }
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, u32> for WaylandApp {
    fn event(state: &mut Self, _: &WpFractionalScaleV1, event: wp_fractional_scale_v1::Event, &name: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if let Some(i) = state.outputs.iter().position(|o| o.name == name) {
                state.outputs[i].frac_120 = Some(scale.max(1));
                let _ = state.render_output(i, qh);
            }
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, u32> for WaylandApp {
    fn event(state: &mut Self, ls: &ZwlrLayerSurfaceV1, event: zwlr_layer_surface_v1::Event, &name: &u32, _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                ls.ack_configure(serial);
                if let Some(i) = state.outputs.iter().position(|o| o.name == name) {
                    state.outputs[i].lw = width;
                    state.outputs[i].lh = height;
                    let _ = state.render_output(i, qh);
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.destroy_output(name),
            _ => {}
        }
    }
}
