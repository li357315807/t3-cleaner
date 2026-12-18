//! 使用已有 `png` 依赖把界面快照写成压缩的 8 位 RGB PNG。

use std::fs::File;
use std::io::{self, BufWriter};
use std::path::Path;

/// 把 `0xAARRGGBB` 格式的像素写成 8 位 RGB 的 PNG。
pub fn write_png(path: &Path, width: u32, height: u32, pixels: &[u32]) -> io::Result<()> {
    let expected = width as usize * height as usize;
    if pixels.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "像素数量与图片尺寸不匹配",
        ));
    }
    let mut rgb = Vec::with_capacity(expected * 3);
    for pixel in pixels {
        rgb.extend_from_slice(&[(pixel >> 16) as u8, (pixel >> 8) as u8, *pixel as u8]);
    }
    let file = File::create(path)?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(io::Error::other)?;
    writer.write_image_data(&rgb).map_err(io::Error::other)
}
