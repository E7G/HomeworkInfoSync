//! 文字点选识别：tract-onnx YOLOv8 检测 + Siamese 字符匹配。
use crate::tcaptcha::CaptchaError;
use ab_glyph::{Font, FontArc};
use image::{GenericImageView, ImageBuffer, Rgb};
use tract_onnx::prelude::*;
use std::sync::OnceLock;

type CachedModel = Box<dyn Runnable + Send + Sync>;

static DETECTOR_MODEL: OnceLock<CachedModel> = OnceLock::new();
static MATCHER_MODEL: OnceLock<CachedModel> = OnceLock::new();

fn detector() -> Result<&'static CachedModel, CaptchaError> {
    if let Some(model) = DETECTOR_MODEL.get() {
        return Ok(model);
    }
    let model: CachedModel = Box::new(tract_onnx::onnx()
        .model_for_read(&mut &DETECTOR[..])
        .map_err(|e| CaptchaError::Solve(format!("YOLO模型: {e}")))?
        .into_optimized()
        .map_err(|e| CaptchaError::Solve(format!("YOLO优化: {e}")))?
        .into_runnable()
        .map_err(|e| CaptchaError::Solve(format!("YOLO runnable: {e}")))?);
    Ok(DETECTOR_MODEL.get_or_init(|| model))
}

fn matcher() -> Result<&'static CachedModel, CaptchaError> {
    if let Some(model) = MATCHER_MODEL.get() {
        return Ok(model);
    }
    let model: CachedModel = Box::new(tract_onnx::onnx()
        .model_for_read(&mut &MATCHER[..])
        .map_err(|e| CaptchaError::Solve(format!("Siamese模型: {e}")))?
        .into_optimized()
        .map_err(|e| CaptchaError::Solve(format!("Siamese优化: {e}")))?
        .into_runnable()
        .map_err(|e| CaptchaError::Solve(format!("Siamese runnable: {e}")))?);
    Ok(MATCHER_MODEL.get_or_init(|| model))
}

const DETECTOR: &[u8] = include_bytes!("data/word_click_detector.onnx");
const MATCHER: &[u8] = include_bytes!("data/word_click_matcher.onnx");
const FONT: &[u8] = include_bytes!("data/font.ttf");

/// Load and optimize both ONNX models ahead of the first login.
pub fn warmup() {
    let _ = detector();
    let _ = matcher();
}

pub fn locate_chars(img_bytes: &[u8], targets: &[char]) -> Result<Vec<(i32, i32)>, CaptchaError> {
    let img = image::load_from_memory(img_bytes)
        .map_err(|e| CaptchaError::Solve(format!("图片解码: {}", e)))?
        .to_rgb8();
    let (w, h) = img.dimensions();
    let size = 320u32;
    let r = (size as f32 / h as f32).min(size as f32 / w as f32);
    let nw = (w as f32 * r).round() as u32;
    let nh = (h as f32 * r).round() as u32;
    let dw = (size as f32 - nw as f32) / 2.0;
    let dh = (size as f32 - nh as f32) / 2.0;
    let resized = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Triangle);
    let mut letter = ImageBuffer::from_pixel(size, size, Rgb([255u8, 255, 255]));
    image::imageops::overlay(&mut letter, &resized, dw.round() as i64, dh.round() as i64);
    let mut input = vec![0f32; (3 * size * size) as usize];
    for (x, y, p) in letter.enumerate_pixels() {
        // YOLO preprocessing mirrors OpenCV BGR -> RGB conversion in the reference solver.
        input[(2 * size * size + y * size + x) as usize] = p[2] as f32 / 255.0;
        input[(1 * size * size + y * size + x) as usize] = p[1] as f32 / 255.0;
        input[(y * size + x) as usize] = p[0] as f32 / 255.0;
    }
    let detect = detector()?;
    let inputs = tract_onnx::prelude::tvec!(tract_onnx::prelude::Tensor::from_shape(
        &[1, 3, 320, 320],
        &input
    )
    .unwrap()
    .into());
    let output = detect
        .run(inputs)
        .map_err(|e| CaptchaError::Solve(format!("YOLO推理: {}", e)))?;
    let out = output[0]
        .to_plain_array_view::<f32>()
        .map_err(|e| CaptchaError::Solve(format!("YOLO输出: {}", e)))?;
    let mut boxes: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
    if out.ndim() == 3 {
        let anchors = out.shape()[2];
        for i in 0..anchors {
            let conf = out[[0, 4, i]];
            if conf < 0.5 {
                continue;
            }
            let bx = out[[0, 0, i]];
            let by = out[[0, 1, i]];
            let bw = out[[0, 2, i]];
            let bh = out[[0, 3, i]];
            let left = ((bx - bw / 2.0 - dw) / r) as i32;
            let top = ((by - bh / 2.0 - dh) / r) as i32;
            let right = ((bx + bw / 2.0 - dw) / r) as i32;
            let bottom = ((by + bh / 2.0 - dh) / r) as i32;
            let x1 = left.max(0);
            let y1 = top.max(1);
            let x2 = right.min(w as i32);
            let y2 = bottom.min(h as i32);
            if x2 > x1 && y2 > y1 {
                boxes.push((x1 as f32, y1 as f32, x2 as f32, y2 as f32, conf));
            }
        }
    }
    boxes.sort_by(|a, b| b.4.partial_cmp(&a.4).unwrap());
    let mut kept: Vec<(f32, f32, f32, f32, f32)> = Vec::new();
    for b in boxes {
        let mut ok = true;
        for k in &kept {
            let iw = (b.2.min(k.2) - b.0.max(k.0)).max(0.0);
            let ih = (b.3.min(k.3) - b.1.max(k.1)).max(0.0);
            let inter = iw * ih;
            let area = (b.2 - b.0) * (b.3 - b.1) + (k.2 - k.0) * (k.3 - k.1) - inter;
            if area > 0.0 && inter / area > 0.7 {
                ok = false;
                break;
            }
        }
        if ok {
            kept.push(b);
        }
    }
    if kept.is_empty() {
        return Err(CaptchaError::Solve("YOLO未检测到字符".into()));
    }
    let matcher = matcher()?;
    let font =
        FontArc::try_from_slice(FONT).map_err(|e| CaptchaError::Solve(format!("字体: {}", e)))?;
    let mut match_state = matcher.spawn().map_err(|e| CaptchaError::Solve(format!("Siamese state: {e}")))?;
    let mut result = Vec::new();
    let mut used = vec![false; kept.len()];
    for ch in targets {
        let ref_img = render_char(&font, *ch);
        let mut best = (-1.0f32, 0usize);
        for (i, b) in kept.iter().enumerate() {
            if used[i] {
                continue;
            }
            let crop = img
                .view(
                    b.0 as u32,
                    b.1 as u32,
                    (b.2 - b.0) as u32,
                    (b.3 - b.1) as u32,
                )
                .to_image();
            let crop =
                image::imageops::resize(&crop, 52, 52, image::imageops::FilterType::Triangle);
            let a = prep(&crop);
            let bb = prep(&ref_img);
            let ins = tract_onnx::prelude::tvec!(a.clone().into(), bb.into());
            if let Ok(o) = match_state.run(ins) {
                if let Ok(v) = o[0].to_plain_array_view::<f32>() {
                    let s = *v.iter().next().unwrap_or(&-1.0);
                    if s > best.0 {
                        best = (s, i);
                    }
                }
            }
        }
        if best.0 < 0.0 {
            continue;
        }
        used[best.1] = true;
        let b = kept[best.1];
        result.push(((b.0 + b.2) as i32 / 2, (b.1 + b.3) as i32 / 2));
    }
    if result.len() != targets.len() {
        return Err(CaptchaError::Solve("部分字符未匹配".into()));
    }
    Ok(result)
}

fn prep(img: &ImageBuffer<Rgb<u8>, Vec<u8>>) -> Tensor {
    let mut data = vec![0f32; 3 * 52 * 52];
    for (x, y, p) in img.enumerate_pixels() {
        // The Siamese model was trained with OpenCV BGR channel order.
        data[(2 * 52 * 52 + y * 52 + x) as usize] = p[0] as f32 / 255.0;
        data[(1 * 52 * 52 + y * 52 + x) as usize] = p[1] as f32 / 255.0;
        data[(y * 52 + x) as usize] = p[2] as f32 / 255.0;
    }
    Tensor::from_shape(&[1, 3, 52, 52], &data).unwrap()
}

fn render_char(font: &FontArc, ch: char) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    let mut img = ImageBuffer::from_pixel(52, 52, Rgb([255u8, 255, 255]));
    let glyph = font
        .glyph_id(ch)
        .with_scale_and_position(40.0f32, ab_glyph::point(5.0, -3.0));
    if let Some(outlined) = font.outline_glyph(glyph) {
        outlined.draw(|x, y, c| {
            if c > 0.25 && x < 52 && y < 52 {
                img.put_pixel(x, y, Rgb([227u8, 178, 56]));
            }
        });
    }
    img
}
