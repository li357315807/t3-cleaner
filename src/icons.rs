//! 各智能体的图标。
//!
//! cpui 的图标只能由直线和圆弧描边组成，而智能体的标志是带曲线的填充图形，所以这里把
//! 标志作为 128 × 128 的位图嵌入。cpui 用最近邻缩放位图，直接缩小会丢掉细节，因此
//! 显示前先按屏幕缩放把位图缩小到实际需要的像素数，并按尺寸缓存。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use cpui::Bitmap;

use crate::scan::Agent;

/// 嵌入位图的边长，单位是像素。
const SOURCE: u32 = 128;

fn source(agent: Agent) -> &'static [u8] {
    match agent {
        Agent::Claude => include_bytes!("../assets/agents/claude.png"),
        Agent::Codex => include_bytes!("../assets/agents/codex.png"),
        Agent::Pi => include_bytes!("../assets/agents/pi.png"),
        Agent::Antigravity => include_bytes!("../assets/agents/antigravity.png"),
    }
}

/// 把 PNG 解码成非预乘的 RGBA 数据。
fn decode(png: &[u8]) -> Option<Vec<u8>> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().ok()?;
    let mut buffer = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buffer).ok()?;
    (info.width == SOURCE && info.color_type == png::ColorType::Rgba).then_some(buffer)
}

/// 把正方形位图按面积平均缩小到 `size × size`。
///
/// 平均在预乘后的数据上进行，否则透明的边缘会把颜色拉暗。
fn shrunk(rgba: &[u8], size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let span = SOURCE as f64 / size as f64;
    for oy in 0..size {
        for ox in 0..size {
            let (x0, y0) = (ox as f64 * span, oy as f64 * span);
            let (mut r, mut g, mut b, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for sy in y0.floor() as u32..(y0 + span).ceil() as u32 {
                let rows = ((y0 + span).min(sy as f64 + 1.0) - y0.max(sy as f64)) as f32;
                for sx in x0.floor() as u32..(x0 + span).ceil() as u32 {
                    let columns = ((x0 + span).min(sx as f64 + 1.0) - x0.max(sx as f64)) as f32;
                    let weight = rows * columns;
                    let i = ((sy * SOURCE + sx) * 4) as usize;
                    let alpha = rgba[i + 3] as f32 / 255.0;
                    r += rgba[i] as f32 * alpha * weight;
                    g += rgba[i + 1] as f32 * alpha * weight;
                    b += rgba[i + 2] as f32 * alpha * weight;
                    a += alpha * weight;
                }
            }
            // `a` 是预乘后 alpha 的加权和，所以 `r / a` 等于原来的颜色。
            let channel = |sum: f32| (sum / a).round().clamp(0.0, 255.0) as u8;
            let alpha = (a / (span * span) as f32 * 255.0).round().clamp(0.0, 255.0) as u8;
            let pixel = if alpha == 0 { [0, 0, 0, 0] } else { [channel(r), channel(g), channel(b), alpha] };
            let i = ((oy * size + ox) * 4) as usize;
            out[i..i + 4].copy_from_slice(&pixel);
        }
    }
    out
}

/// 把正方形位图按面积平均缩小到 `size × size`。
fn shrink(rgba: &[u8], size: u32) -> Bitmap {
    Bitmap::from_rgba(size, size, shrunk(rgba, size)).expect("缩小后的数据长度总是宽度 × 高度 × 4 字节")
}

#[derive(Default)]
struct Cache {
    /// 解码后的原始位图。
    sources: HashMap<Agent, Vec<u8>>,
    /// 缩小后的位图，键是 (智能体, 单色图标的颜色, 边长)。
    small: HashMap<(Agent, u32, u32), Bitmap>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// 智能体的图标，边长为 `size` 像素。
///
/// OpenAI 的标志是单色的，显示成 `ink`（`0xRRGGBB`），以便在浅色和深色主题下都看得清。
pub fn agent(agent: Agent, size: u32, ink: u32) -> Bitmap {
    let size = size.max(1);
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(bitmap) = cache.small.get(&(agent, ink, size)) {
        return bitmap.clone();
    }
    let mut rgba = cache
        .sources
        .entry(agent)
        .or_insert_with(|| decode(source(agent)).expect("嵌入的智能体图标必须是 128 × 128 的 RGBA PNG"))
        .clone();
    if agent == Agent::Codex {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[..3].copy_from_slice(&[(ink >> 16) as u8, (ink >> 8) as u8, ink as u8]);
        }
    }
    let bitmap = shrink(&rgba, size);
    cache.small.insert((agent, ink, size), bitmap.clone());
    bitmap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn averages_in_premultiplied_space() {
        // 左半边是半透明的橙色，右半边完全透明。
        let mut rgba = vec![0u8; (SOURCE * SOURCE * 4) as usize];
        for y in 0..SOURCE {
            for x in 0..SOURCE / 2 {
                let i = ((y * SOURCE + x) * 4) as usize;
                rgba[i..i + 4].copy_from_slice(&[217, 119, 87, 128]);
            }
        }
        let small = shrunk(&rgba, 8);
        let pixel = |x: usize, y: usize| small[(y * 8 + x) * 4..][..4].to_vec();
        // 平均后颜色和透明度都不变：没有被透明像素拉暗，也没有变白；透明的那一半保持透明。
        assert_eq!(pixel(0, 0), vec![217, 119, 87, 128]);
        assert_eq!(pixel(0, 7), vec![217, 119, 87, 128]);
        assert_eq!(pixel(7, 0), vec![0, 0, 0, 0]);
    }

    #[test]
    fn embeds_an_icon_for_every_agent() {
        for name in [Agent::Claude, Agent::Codex, Agent::Pi, Agent::Antigravity] {
            assert_eq!(agent(name, 18, 0x1f2733).size(), (18, 18));
            assert_eq!(agent(name, 35, 0xe8eaed).size(), (35, 35));
        }
    }
}
