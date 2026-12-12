use crate::image_cache::{collect_paths, read_baked, DRM_FORMAT_XRGB8888};
use anyhow::{Context, Result};
use rustix::fs::{major, minor};
use std::collections::HashMap;
use std::fs;
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Command;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_compositor::WlCompositor,
    wl_output::{self, WlOutput},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::{
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

struct OutputEntry {
    name: u32,
    output: WlOutput,
    scale: u32,
    frac_120: Option<u32>,
    lw: u32,
    lh: u32,
    surface: Option<WlSurface>,
    layer_surface: Option<ZwlrLayerSurfaceV1>,
    viewport: Option<WpViewport>,
    frac_scale: Option<WpFractionalScaleV1>,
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
    pub count: usize,
    pub current_idx: usize,

    compositor: Option<WlCompositor>,
    layer_shell: Option<ZwlrLayerShellV1>,
    viewporter: Option<WpViewporter>,
    frac_mgr: Option<WpFractionalScaleManagerV1>,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    dmabuf_feedback: Option<ZwpLinuxDmabufFeedbackV1>,
    drm_node: Option<PathBuf>,

    outputs: Vec<OutputEntry>,
    baked: HashMap<(u32, u32), Vec<WlBuffer>>,
    bake_seq: u64,
}

impl WaylandApp {
    pub fn new(dir: PathBuf, mode: String, initial_idx: usize) -> Result<Self> {
        let count = collect_paths(&dir, &mode)?.len();
        Ok(Self {
            dir,
            mode,
            count,
            current_idx: initial_idx % count,
            compositor: None,
            layer_shell: None,
            viewporter: None,
            frac_mgr: None,
            dmabuf: None,
            dmabuf_feedback: None,
            drm_node: None,
            outputs: Vec::new(),
            baked: HashMap::new(),
            bake_seq: 0,
        })
    }

    pub fn init_feedback(&mut self, qh: &QueueHandle<Self>) {
        if let Some(dmabuf) = &self.dmabuf {
            if dmabuf.version() >= 4 {
                self.dmabuf_feedback = Some(dmabuf.get_default_feedback(qh, ()));
            }
        }
    }

    pub fn init_surfaces(&mut self, qh: &QueueHandle<Self>) {
        for i in 0..self.outputs.len() {
            self.ensure_surface(i, qh);
        }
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

    fn bake_for_size(&mut self, w: u32, h: u32, qh: &QueueHandle<Self>) -> Result<()> {
        if self.baked.contains_key(&(w, h)) {
            return Ok(());
        }
        let Some(dmabuf) = &self.dmabuf else {
            return Ok(());
        };

        let drm = self.drm_node.clone().unwrap_or_else(|| PathBuf::from("/dev/dri/renderD128"));
        self.bake_seq += 1;
        let rt = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
        let sock_path = rt.join(format!("superbg-bake-{}-{}.sock", std::process::id(), self.bake_seq));
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path)?;

        let exe = std::env::current_exe()?;
        listener.set_nonblocking(true)?;
        let mut child = Command::new(exe)
            .args(["bake", "--sock"])
            .arg(&sock_path)
            .arg("--drm")
            .arg(&drm)
            .arg("--dir")
            .arg(&self.dir)
            .args(["--mode", &self.mode, "--w", &w.to_string(), "--h", &h.to_string()])
            .spawn()
            .context("spawning bake worker")?;

        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if let Some(status) = child.try_wait()? {
                        let _ = fs::remove_file(&sock_path);
                        anyhow::bail!("bake worker exited early with {status}");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => {
                    let _ = child.wait();
                    let _ = fs::remove_file(&sock_path);
                    return Err(e.into());
                }
            }
        };
        stream.set_nonblocking(false)?;
        let baked_imgs = read_baked(&mut stream);
        let status = child.wait()?;
        let _ = fs::remove_file(&sock_path);
        let baked_imgs = baked_imgs?;
        if !status.success() {
            anyhow::bail!("bake worker exited with {status}");
        }

        let mut buffers = Vec::with_capacity(baked_imgs.len());
        for img in baked_imgs {
            let params = dmabuf.create_params(qh, ());
            for (i, p) in img.planes.iter().enumerate() {
                params.add(
                    p.fd.as_fd(),
                    i as u32,
                    p.offset,
                    p.stride,
                    (img.modifier >> 32) as u32,
                    img.modifier as u32,
                );
            }
            let buf = params.create_immed(
                w as i32,
                h as i32,
                DRM_FORMAT_XRGB8888,
                zwp_linux_buffer_params_v1::Flags::empty(),
                qh,
                (),
            );
            params.destroy();
            buffers.push(buf);
        }

        self.count = buffers.len().max(1);
        self.current_idx %= self.count;
        self.baked.insert((w, h), buffers);
        Ok(())
    }

    fn commit_output(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        let Some((pw, ph)) = self.outputs[idx].phys_size() else {
            return;
        };
        if self.bake_for_size(pw, ph, qh).is_err() {
            return;
        }
        let out = &self.outputs[idx];
        let (Some(surf), Some(buf)) = (&out.surface, self.baked.get(&(pw, ph)).and_then(|v| v.get(self.current_idx))) else {
            return;
        };
        if let Some(vp) = &out.viewport {
            vp.set_destination(out.lw as i32, out.lh as i32);
        }
        if let Some(comp) = &self.compositor {
            let reg = comp.create_region(qh, ());
            reg.add(0, 0, out.lw as i32, out.lh as i32);
            surf.set_opaque_region(Some(&reg));
            reg.destroy();
        }
        surf.attach(Some(buf), 0, 0);
        surf.damage_buffer(0, 0, i32::MAX, i32::MAX);
        surf.commit();
    }

    fn prune_unused_buffers(&mut self) {
        let needed: Vec<(u32, u32)> = self.outputs.iter().filter_map(|o| o.phys_size()).collect();
        self.baked.retain(|size, bufs| {
            if needed.contains(size) {
                true
            } else {
                for b in bufs.drain(..) {
                    b.destroy();
                }
                false
            }
        });
    }

    pub fn set_index(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        if self.count == 0 {
            return;
        }
        self.current_idx = idx % self.count;
        for i in 0..self.outputs.len() {
            self.commit_output(i, qh);
        }
    }

    pub fn set_mode(&mut self, mode: String, qh: &QueueHandle<Self>) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        let count = collect_paths(&self.dir, &mode)?.len();
        self.mode = mode;
        self.count = count;
        self.current_idx %= count;

        let old: Vec<_> = self.baked.drain().collect();
        for i in 0..self.outputs.len() {
            self.commit_output(i, qh);
        }
        for (_, bufs) in old {
            for b in bufs {
                b.destroy();
            }
        }
        Ok(())
    }

    fn destroy_output(&mut self, name: u32) {
        if let Some(pos) = self.outputs.iter().position(|o| o.name == name) {
            let out = self.outputs.remove(pos);
            if let Some(fs) = out.frac_scale { fs.destroy(); }
            if let Some(vp) = out.viewport { vp.destroy(); }
            if let Some(ls) = out.layer_surface { ls.destroy(); }
            if let Some(s) = out.surface { s.destroy(); }
            out.output.release();
            self.prune_unused_buffers();
        }
    }
}

fn resolve_render_node(dev: u64) -> Option<PathBuf> {
    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")) {
                if let Ok(meta) = fs::metadata(&p) {
                    if meta.rdev() == dev {
                        return Some(p);
                    }
                }
            }
        }
    }
    let sys = format!("/sys/dev/char/{}:{}/device/drm", major(dev), minor(dev));
    if let Ok(entries) = fs::read_dir(sys) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with("renderD") {
                    return Some(PathBuf::from("/dev/dri").join(name));
                }
            }
        }
    }
    None
}

delegate_noop!(WaylandApp: ignore WlCompositor);
delegate_noop!(WaylandApp: ignore WlRegion);
delegate_noop!(WaylandApp: ignore WlSurface);
delegate_noop!(WaylandApp: ignore WlBuffer);
delegate_noop!(WaylandApp: ignore ZwlrLayerShellV1);
delegate_noop!(WaylandApp: ignore WpViewporter);
delegate_noop!(WaylandApp: ignore WpViewport);
delegate_noop!(WaylandApp: ignore WpFractionalScaleManagerV1);
delegate_noop!(WaylandApp: ignore ZwpLinuxDmabufV1);
delegate_noop!(WaylandApp: ignore ZwpLinuxBufferParamsV1);

impl Dispatch<WlRegistry, ()> for WaylandApp {
    fn event(state: &mut Self, reg: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "wl_compositor" => state.compositor = Some(reg.bind(name, version.min(6), qh, ())),
                "zwlr_layer_shell_v1" => state.layer_shell = Some(reg.bind(name, version.min(4), qh, ())),
                "wp_viewporter" => state.viewporter = Some(reg.bind(name, version.min(1), qh, ())),
                "wp_fractional_scale_manager_v1" => state.frac_mgr = Some(reg.bind(name, version.min(1), qh, ())),
                "zwp_linux_dmabuf_v1" => state.dmabuf = Some(reg.bind(name, version.min(4), qh, ())),
                "wl_output" => {
                    let output = reg.bind(name, version.min(4), qh, name);
                    state.outputs.push(OutputEntry {
                        name,
                        output,
                        scale: 1,
                        frac_120: None,
                        lw: 0,
                        lh: 0,
                        surface: None,
                        layer_surface: None,
                        viewport: None,
                        frac_scale: None,
                    });
                    if state.dmabuf.is_some() {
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
                state.commit_output(i, qh);
                state.prune_unused_buffers();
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
                state.commit_output(i, qh);
                state.prune_unused_buffers();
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
                    state.commit_output(i, qh);
                    state.prune_unused_buffers();
                }
            }
            zwlr_layer_surface_v1::Event::Closed => state.destroy_output(name),
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for WaylandApp {
    fn event(state: &mut Self, _: &ZwpLinuxDmabufFeedbackV1, event: zwp_linux_dmabuf_feedback_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event {
            if device.len() >= 8 {
                let dev = u64::from_ne_bytes(device[..8].try_into().unwrap());
                state.drm_node = resolve_render_node(dev);
            }
        }
    }
}
