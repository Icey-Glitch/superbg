use anyhow::{bail, Context, Result};
use glow::HasContext;
use std::path::{Path, PathBuf};

pub struct GpuTexture {
    pub tex: glow::Texture,
    pub width: u32,
    pub height: u32,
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

pub fn upload_textures(gl: &glow::Context, paths: &[PathBuf]) -> Result<Vec<GpuTexture>> {
    let mut textures = Vec::with_capacity(paths.len());
    unsafe {
        gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
        for path in paths {
            let img = image::open(path)
                .with_context(|| format!("decoding {}", path.display()))?
                .to_rgb8();
            let (width, height) = (img.width(), img.height());
            let tex = gl.create_texture().map_err(|e| anyhow::anyhow!(e))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(tex));
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR_MIPMAP_LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGB as i32,
                width as i32,
                height as i32,
                0,
                glow::RGB,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(img.as_raw())),
            );
            gl.generate_mipmap(glow::TEXTURE_2D);
            textures.push(GpuTexture { tex, width, height });
        }
        gl.bind_texture(glow::TEXTURE_2D, None);
    }
    Ok(textures)
}

pub fn destroy_textures(gl: &glow::Context, textures: Vec<GpuTexture>) {
    unsafe {
        for t in textures {
            gl.delete_texture(t.tex);
        }
    }
}
