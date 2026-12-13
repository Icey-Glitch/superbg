use anyhow::{anyhow, bail, Context, Result};
use glow::HasContext;
use khronos_egl as egl;
use passfd::FdPassingExt;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

pub const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;

const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_WIDTH: usize = 0x3057;
const EGL_HEIGHT: usize = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: usize = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: usize = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: usize = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: usize = 0x3274;
const EGL_DMA_BUF_PLANE1_FD_EXT: usize = 0x3275;
const EGL_DMA_BUF_PLANE1_OFFSET_EXT: usize = 0x3276;
const EGL_DMA_BUF_PLANE1_PITCH_EXT: usize = 0x3277;
const EGL_DMA_BUF_PLANE2_FD_EXT: usize = 0x3278;
const EGL_DMA_BUF_PLANE2_OFFSET_EXT: usize = 0x3279;
const EGL_DMA_BUF_PLANE2_PITCH_EXT: usize = 0x327A;
const EGL_DMA_BUF_PLANE3_FD_EXT: usize = 0x3440;
const EGL_DMA_BUF_PLANE3_OFFSET_EXT: usize = 0x3441;
const EGL_DMA_BUF_PLANE3_PITCH_EXT: usize = 0x3442;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: usize = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: usize = 0x3444;
const EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT: usize = 0x3445;
const EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT: usize = 0x3446;
const EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT: usize = 0x3447;
const EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT: usize = 0x3448;
const EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT: usize = 0x3449;
const EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT: usize = 0x344A;

const PLANE_ATTRS: [[usize; 5]; 4] = [
    [EGL_DMA_BUF_PLANE0_FD_EXT, EGL_DMA_BUF_PLANE0_OFFSET_EXT, EGL_DMA_BUF_PLANE0_PITCH_EXT, EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT],
    [EGL_DMA_BUF_PLANE1_FD_EXT, EGL_DMA_BUF_PLANE1_OFFSET_EXT, EGL_DMA_BUF_PLANE1_PITCH_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT],
    [EGL_DMA_BUF_PLANE2_FD_EXT, EGL_DMA_BUF_PLANE2_OFFSET_EXT, EGL_DMA_BUF_PLANE2_PITCH_EXT, EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT],
    [EGL_DMA_BUF_PLANE3_FD_EXT, EGL_DMA_BUF_PLANE3_OFFSET_EXT, EGL_DMA_BUF_PLANE3_PITCH_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT, EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT],
];

const VERT: &str = "attribute vec2 p;uniform vec2 s;varying vec2 u;void main(){gl_Position=vec4(p,0.,1.);u=(vec2(p.x*.5+.5,p.y*.5+.5)-.5)*s+.5;}";
const FRAG: &str = "precision mediump float;uniform sampler2D t;varying vec2 u;void main(){gl_FragColor=texture2D(t,u);}";

#[repr(C)]
struct GbmDevice {
    _private: [u8; 0],
}
#[repr(C)]
struct GbmBo {
    _private: [u8; 0],
}

extern "C" {
    fn gbm_create_device(fd: i32) -> *mut GbmDevice;
    fn gbm_device_destroy(gbm: *mut GbmDevice);
    fn gbm_bo_create(gbm: *mut GbmDevice, width: u32, height: u32, format: u32, flags: u32) -> *mut GbmBo;
    fn gbm_bo_destroy(bo: *mut GbmBo);
    fn gbm_bo_get_plane_count(bo: *mut GbmBo) -> i32;
    fn gbm_bo_get_fd_for_plane(bo: *mut GbmBo, plane: i32) -> i32;
    fn gbm_bo_get_fd(bo: *mut GbmBo) -> i32;
    fn gbm_bo_get_stride_for_plane(bo: *mut GbmBo, plane: i32) -> u32;
    fn gbm_bo_get_offset(bo: *mut GbmBo, plane: i32) -> u32;
    fn gbm_bo_get_modifier(bo: *mut GbmBo) -> u64;
}

pub struct BakedPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

pub struct BakedImage {
    pub modifier: u64,
    pub planes: Vec<BakedPlane>,
}

fn is_image(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref(),
        Some("jpg" | "jpeg" | "png")
    )
}

pub fn collect_paths(dir: &Path, mode: &str) -> Result<Vec<PathBuf>> {
    let mut themed = Vec::new();
    let mut plain = Vec::new();
    let suffix = format!("-{mode}");

    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if !path.is_file() || !is_image(&path) {
            continue;
        }
        if let Some(idx) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_suffix(&suffix))
            .and_then(|n| n.parse::<usize>().ok())
        {
            themed.push((idx, path));
        } else {
            plain.push(path);
        }
    }

    if !themed.is_empty() {
        themed.sort_by_key(|(idx, _)| *idx);
        return Ok(themed.into_iter().map(|(_, p)| p).collect());
    }

    plain.sort();
    if plain.is_empty() {
        bail!("no images found in {}", dir.display());
    }
    Ok(plain)
}

pub fn write_baked(stream: &mut UnixStream, images: &[BakedImage]) -> Result<()> {
    stream.write_all(&(images.len() as u32).to_le_bytes())?;
    for img in images {
        stream.write_all(&img.modifier.to_le_bytes())?;
        stream.write_all(&(img.planes.len() as u32).to_le_bytes())?;
        for p in &img.planes {
            stream.write_all(&p.offset.to_le_bytes())?;
            stream.write_all(&p.stride.to_le_bytes())?;
            stream.send_fd(p.fd.as_raw_fd())?;
        }
    }
    Ok(())
}

pub fn read_baked(stream: &mut UnixStream) -> Result<Vec<BakedImage>> {
    let mut u32b = [0u8; 4];
    let mut u64b = [0u8; 8];
    stream.read_exact(&mut u32b)?;
    let n_imgs = u32::from_le_bytes(u32b) as usize;
    let mut out = Vec::with_capacity(n_imgs);

    for _ in 0..n_imgs {
        stream.read_exact(&mut u64b)?;
        let modifier = u64::from_le_bytes(u64b);
        stream.read_exact(&mut u32b)?;
        let n_planes = u32::from_le_bytes(u32b) as usize;
        let mut planes = Vec::with_capacity(n_planes);
        for _ in 0..n_planes {
            stream.read_exact(&mut u32b)?;
            let offset = u32::from_le_bytes(u32b);
            stream.read_exact(&mut u32b)?;
            let stride = u32::from_le_bytes(u32b);
            let raw_fd = stream.recv_fd()?;
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            planes.push(BakedPlane { fd, offset, stride });
        }
        out.push(BakedImage { modifier, planes });
    }
    Ok(out)
}

pub fn run_baker(sock: &Path, drm: &Path, dir: &Path, mode: &str, w: u32, h: u32) -> Result<()> {
    let paths = collect_paths(dir, mode)?;
    let drm_file = OpenOptions::new().read(true).write(true).open(drm).with_context(|| format!("opening {}", drm.display()))?;
    let gbm = unsafe { gbm_create_device(drm_file.as_raw_fd()) };
    if gbm.is_null() {
        bail!("gbm_create_device failed");
    }

    let res = bake_all(gbm, &paths, w, h);
    unsafe { gbm_device_destroy(gbm) };
    let images = res?;

    let mut stream = UnixStream::connect(sock)?;
    write_baked(&mut stream, &images)?;
    Ok(())
}

fn bake_all(gbm: *mut GbmDevice, paths: &[PathBuf], w: u32, h: u32) -> Result<Vec<BakedImage>> {
    let egl = egl::Instance::new(egl::Static);
    let display = unsafe {
        egl.get_platform_display(EGL_PLATFORM_GBM_KHR, gbm as *mut c_void, &[egl::NONE as usize])
    }
    .context("eglGetPlatformDisplay")?;
    egl.initialize(display).context("eglInitialize")?;
    egl.bind_api(egl::OPENGL_ES_API).context("eglBindAPI")?;

    let config = egl
        .choose_first_config(display, &[egl::RENDERABLE_TYPE, egl::OPENGL_ES2_BIT, egl::NONE])?
        .ok_or_else(|| anyhow!("no EGL config"))?;
    let ctx = egl.create_context(display, config, None, &[egl::CONTEXT_CLIENT_VERSION, 2, egl::NONE])?;
    egl.make_current(display, None, None, Some(ctx)).context("eglMakeCurrent")?;

    let gl = unsafe {
        glow::Context::from_loader_function(|s| egl.get_proc_address(s).map_or(std::ptr::null(), |p| p as *const _))
    };
    let image_target_rb: extern "system" fn(u32, *const c_void) = unsafe {
        let p = egl
            .get_proc_address("glEGLImageTargetRenderbufferStorageOES")
            .ok_or_else(|| anyhow!("missing glEGLImageTargetRenderbufferStorageOES"))?;
        std::mem::transmute(p)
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

    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let baked = bake_one(gbm, &egl, display, &gl, image_target_rb, program, vbo, u_scale.as_ref(), path, w, h)?;
        out.push(baked);
    }

    unsafe {
        gl.delete_buffer(vbo);
        gl.delete_program(program);
    }
    let _ = egl.make_current(display, None, None, None);
    let _ = egl.destroy_context(display, ctx);
    let _ = egl.terminate(display);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn bake_one(
    gbm: *mut GbmDevice,
    egl: &egl::Instance<egl::Static>,
    display: egl::Display,
    gl: &glow::Context,
    image_target_rb: extern "system" fn(u32, *const c_void),
    program: glow::Program,
    vbo: glow::Buffer,
    u_scale: Option<&glow::UniformLocation>,
    path: &Path,
    w: u32,
    h: u32,
) -> Result<BakedImage> {
    let mut last_err = None;
    for flags in [GBM_BO_USE_RENDERING, GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR] {
        match try_bake_bo(gbm, egl, display, gl, image_target_rb, program, vbo, u_scale, path, w, h, flags) {
            Ok(img) => return Ok(img),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap())
}

#[allow(clippy::too_many_arguments)]
fn try_bake_bo(
    gbm: *mut GbmDevice,
    egl: &egl::Instance<egl::Static>,
    display: egl::Display,
    gl: &glow::Context,
    image_target_rb: extern "system" fn(u32, *const c_void),
    program: glow::Program,
    vbo: glow::Buffer,
    u_scale: Option<&glow::UniformLocation>,
    path: &Path,
    w: u32,
    h: u32,
    flags: u32,
) -> Result<BakedImage> {
    let bo = unsafe { gbm_bo_create(gbm, w, h, DRM_FORMAT_XRGB8888, flags) };
    if bo.is_null() {
        bail!("gbm_bo_create failed");
    }

    let result = (|| -> Result<BakedImage> {
        let plane_count = unsafe { gbm_bo_get_plane_count(bo) }.clamp(1, 4) as usize;
        let modifier = unsafe { gbm_bo_get_modifier(bo) };
        let mut planes = Vec::with_capacity(plane_count);

        for p in 0..plane_count {
            let raw_fd = unsafe {
                let fd = gbm_bo_get_fd_for_plane(bo, p as i32);
                if fd >= 0 || p > 0 { fd } else { gbm_bo_get_fd(bo) }
            };
            if raw_fd < 0 {
                bail!("gbm_bo_get_fd failed");
            }
            planes.push(BakedPlane {
                fd: unsafe { OwnedFd::from_raw_fd(raw_fd) },
                offset: unsafe { gbm_bo_get_offset(bo, p as i32) },
                stride: unsafe { gbm_bo_get_stride_for_plane(bo, p as i32) },
            });
        }

        let mut attrs = vec![
            EGL_WIDTH, w as usize,
            EGL_HEIGHT, h as usize,
            EGL_LINUX_DRM_FOURCC_EXT, DRM_FORMAT_XRGB8888 as usize,
        ];
        for (i, p) in planes.iter().enumerate() {
            attrs.extend_from_slice(&[
                PLANE_ATTRS[i][0], p.fd.as_raw_fd() as usize,
                PLANE_ATTRS[i][1], p.offset as usize,
                PLANE_ATTRS[i][2], p.stride as usize,
            ]);
            if modifier != DRM_FORMAT_MOD_INVALID {
                attrs.extend_from_slice(&[
                    PLANE_ATTRS[i][3], (modifier as u32) as usize,
                    PLANE_ATTRS[i][4], ((modifier >> 32) as u32) as usize,
                ]);
            }
        }
        attrs.push(egl::NONE as usize);

        let no_ctx = unsafe { egl::Context::from_ptr(std::ptr::null_mut()) };
        let no_buf = unsafe { egl::ClientBuffer::from_ptr(std::ptr::null_mut()) };
        let egl_img = egl.create_image(display, no_ctx, EGL_LINUX_DMA_BUF_EXT, no_buf, &attrs)?;

        let render_res = (|| -> Result<()> {
            unsafe {
                let rbo = gl.create_renderbuffer().map_err(|e| anyhow!(e))?;
                let fbo = gl.create_framebuffer().map_err(|e| anyhow!(e))?;
                gl.bind_renderbuffer(glow::RENDERBUFFER, Some(rbo));
                image_target_rb(glow::RENDERBUFFER, egl_img.as_ptr());
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                gl.framebuffer_renderbuffer(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::RENDERBUFFER, Some(rbo));

                if gl.check_framebuffer_status(glow::FRAMEBUFFER) != glow::FRAMEBUFFER_COMPLETE {
                    gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                    gl.delete_framebuffer(fbo);
                    gl.delete_renderbuffer(rbo);
                    bail!("incomplete dmabuf framebuffer");
                }

                let src = image::open(path)
                    .with_context(|| format!("decoding {}", path.display()))?
                    .to_rgb8();
                let (sw, sh) = (src.width(), src.height());
                let tex = gl.create_texture().map_err(|e| anyhow!(e))?;
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
                gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
                gl.tex_image_2d(
                    glow::TEXTURE_2D, 0, glow::RGB as i32,
                    sw as i32, sh as i32, 0,
                    glow::RGB, glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(src.as_raw())),
                );
                gl.generate_mipmap(glow::TEXTURE_2D);

                let ia = sw as f32 / sh.max(1) as f32;
                let wa = w as f32 / h.max(1) as f32;
                let (sx, sy) = if ia > wa { (wa / ia, 1.0) } else { (1.0, ia / wa) };

                gl.viewport(0, 0, w as i32, h as i32);
                gl.use_program(Some(program));
                gl.uniform_2_f32(u_scale, sx, sy);
                gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                gl.enable_vertex_attrib_array(0);
                gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
                gl.finish();

                gl.delete_texture(tex);
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                gl.delete_framebuffer(fbo);
                gl.delete_renderbuffer(rbo);
            }
            Ok(())
        })();

        let _ = egl.destroy_image(display, egl_img);
        render_res?;
        Ok(BakedImage { modifier, planes })
    })();

    unsafe { gbm_bo_destroy(bo) };
    result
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
