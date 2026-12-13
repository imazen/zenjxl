//! Shared PNG loading and synthetic test image helpers for example harnesses.
//!
//! Ported from `imazen/zenjpeg` (`zenjpeg-bench-utils/src/lib.rs`, commit
//! `0a2d8858a4aa4e13e06b9e9e4f512bf86df44388`) so example harnesses can decode
//! PNG inputs via `png` without pulling legacy `zencodec` / `zenpixels` graph
//! identities into the dev-dependency tree.
#![allow(dead_code)]

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use imgref::ImgVec;
use rgb::RGB8;

/// RGB image buffer (owned).
pub type RgbImage = ImgVec<RGB8>;

/// Locate the codec-corpus directory if available locally.
#[must_use]
pub fn codec_corpus_dir() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CODEC_CORPUS_DIR") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        manifest_dir.join("../codec-eval/codec-corpus"),
        manifest_dir.join("../codec-corpus"),
        manifest_dir.join("../../codec-eval/codec-corpus"),
        manifest_dir.join("../../codec-corpus"),
    ];
    candidates.into_iter().find(|p| p.exists())
}

/// Load a PNG file from disk into a tightly packed 8-bit RGB image.
pub fn load_png(path: &Path) -> Result<RgbImage, String> {
    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|e| format!("read PNG header {}: {e}", path.display()))?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| format!("decode PNG frame {}: {e}", path.display()))?;
    let data = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;

    let pixels = match info.color_type {
        png::ColorType::Rgb => data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| RGB8::new(c[0], c[1], c[2]))
            .collect(),
        png::ColorType::Rgba => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| RGB8::new(c[0], c[1], c[2]))
            .collect(),
        png::ColorType::Grayscale => data.iter().map(|&v| RGB8::new(v, v, v)).collect(),
        png::ColorType::GrayscaleAlpha => data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| RGB8::new(c[0], c[0], c[0]))
            .collect(),
        other => {
            return Err(format!(
                "unsupported expanded PNG color type {other:?} in {}",
                path.display()
            ));
        }
    };
    Ok(ImgVec::new(pixels, w, h))
}

/// Generate a black/white checkerboard with specified block size.
#[must_use]
pub fn generate_checkerboard(width: u32, height: u32, block_size: u32) -> RgbImage {
    let mut pixels = Vec::with_capacity((width * height) as usize);
    let bs = block_size.max(1);

    for y in 0..height {
        for x in 0..width {
            let bx = x / bs;
            let by = y / bs;
            let v = if (bx + by).is_multiple_of(2) { 255 } else { 0 };
            pixels.push(RGB8::new(v, v, v));
        }
    }

    ImgVec::new(pixels, width as usize, height as usize)
}

/// Generate deterministic pseudo-random noise using an LCG.
#[must_use]
pub fn generate_noise(width: u32, height: u32, seed: u64) -> RgbImage {
    let mut pixels = Vec::with_capacity((width * height) as usize);
    let mut state = seed;

    const A: u64 = 1_103_515_245;
    const C: u64 = 12_345;
    const M: u64 = 1 << 31;

    for _ in 0..height {
        for _ in 0..width {
            let r = {
                state = (A.wrapping_mul(state).wrapping_add(C)) % M;
                ((state >> 16) & 0xFF) as u8
            };
            let g = {
                state = (A.wrapping_mul(state).wrapping_add(C)) % M;
                ((state >> 16) & 0xFF) as u8
            };
            let b = {
                state = (A.wrapping_mul(state).wrapping_add(C)) % M;
                ((state >> 16) & 0xFF) as u8
            };
            pixels.push(RGB8::new(r, g, b));
        }
    }

    ImgVec::new(pixels, width as usize, height as usize)
}

/// Generate a smooth photo-like synthetic image.
#[must_use]
pub fn generate_photo_like(width: u32, height: u32) -> RgbImage {
    let mut pixels = Vec::with_capacity((width * height) as usize);
    let w = width as f32;
    let h = height as f32;

    for y in 0..height {
        for x in 0..width {
            let fx = x as f32 / w;
            let fy = y as f32 / h;

            let r = ((fx * std::f32::consts::TAU).sin() * 40.0 + 120.0) as u8;
            let g = ((fy * std::f32::consts::TAU).cos() * 50.0 + 100.0) as u8;
            let b = (((fx + fy) * std::f32::consts::TAU).sin() * 30.0 + 90.0) as u8;

            pixels.push(RGB8::new(r, g, b));
        }
    }

    ImgVec::new(pixels, width as usize, height as usize)
}

/// Generate a complex mixed-frequency synthetic pattern.
#[must_use]
pub fn generate_complex(width: u32, height: u32) -> RgbImage {
    let mut pixels = Vec::with_capacity((width * height) as usize);
    let w = width as f64;
    let h = height as f64;

    for y in 0..height {
        for x in 0..width {
            let fx = x as f64 / w;
            let fy = y as f64 / h;

            let r = ((fx * 255.0) + (fx * fy * 50.0).sin() * 30.0).clamp(0.0, 255.0) as u8;
            let g = ((fy * 255.0) + (fx * fy * 100.0).cos() * 40.0).clamp(0.0, 255.0) as u8;
            let b = (128.0 + ((fx + fy) * 50.0).sin() * 50.0).clamp(0.0, 255.0) as u8;

            pixels.push(RGB8::new(r, g, b));
        }
    }

    ImgVec::new(pixels, width as usize, height as usize)
}
