//! The macOS HUD shader (`platform/macos/dictation_indicator.metal`)
//! evaluated on the CPU, pixel by pixel, for a 32-bit ARGB Linux X11/XWayland
//! overlay window. Same inputs (`HudFrame`), same math; keep the two in step.
//! Pure, so the macOS test run (`linux_pure`) checks it too.

use crate::hud_model::{HudFrame, WINDOW_WIDTH};
use crate::hud_settings::HudPosition;

type Vec3 = [f32; 3];

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn mix3(a: Vec3, b: Vec3, t: f32) -> Vec3 {
    [mix(a[0], b[0], t), mix(a[1], b[1], t), mix(a[2], b[2], t)]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn rounded_box(point: (f32, f32), half_size: (f32, f32), radius: f32) -> f32 {
    let qx = point.0.abs() - half_size.0 + radius;
    let qy = point.1.abs() - half_size.1 + radius;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - radius
}

fn coverage(distance: f32, softness: f32) -> f32 {
    smoothstep(softness, -softness, distance)
}

fn glow(distance: f32, radius: f32) -> f32 {
    let outside = distance.max(0.0);
    (-outside * outside / (radius * radius).max(0.001)).exp2()
}

/// Premultiplied color and alpha, as the shader accumulates them.
#[derive(Clone, Copy, Default)]
struct Pixel {
    rgb: Vec3,
    a: f32,
}

impl Pixel {
    fn composite(&mut self, color: Vec3, alpha: f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        for channel in 0..3 {
            self.rgb[channel] = color[channel] * alpha + self.rgb[channel] * (1.0 - alpha);
        }
        self.a = alpha + self.a * (1.0 - alpha);
    }
}

fn rotate_hue(color: Vec3, turns: f32) -> Vec3 {
    if turns.abs() < 0.000_001 {
        return color;
    }
    let upper = color[0].max(color[1]).max(color[2]);
    let lower = color[0].min(color[1]).min(color[2]);
    let chroma = upper - lower;
    if chroma < 0.000_001 {
        return color;
    }
    let sector = if upper == color[0] {
        (color[1] - color[2]) / chroma
    } else if upper == color[1] {
        (color[2] - color[0]) / chroma + 2.0
    } else {
        (color[0] - color[1]) / chroma + 4.0
    };
    let sector = (sector / 6.0 + turns).rem_euclid(1.0) * 6.0;
    let middle = chroma * (1.0 - ((sector % 2.0) - 1.0).abs());
    let rotated = match sector {
        s if s < 1.0 => [chroma, middle, 0.0],
        s if s < 2.0 => [middle, chroma, 0.0],
        s if s < 3.0 => [0.0, chroma, middle],
        s if s < 4.0 => [0.0, middle, chroma],
        s if s < 5.0 => [middle, 0.0, chroma],
        _ => [chroma, 0.0, middle],
    };
    [rotated[0] + lower, rotated[1] + lower, rotated[2] + lower]
}

fn wave(x: f32, start: f32, end: f32, amplitude: f32, frequency: f32, phase: f32) -> f32 {
    let progress = ((x - start) / (end - start).max(0.001)).clamp(0.0, 1.0);
    amplitude * (progress * std::f32::consts::PI).sin() * (x * frequency + phase).sin()
}

fn wave_distance(
    point: (f32, f32),
    start: f32,
    end: f32,
    amplitude: f32,
    frequency: f32,
    phase: f32,
) -> f32 {
    let step = 0.05;
    let y = wave(point.0, start, end, amplitude, frequency, phase);
    let slope = (wave(point.0 + step, start, end, amplitude, frequency, phase)
        - wave(point.0 - step, start, end, amplitude, frequency, phase))
        / (2.0 * step);
    (point.1 - y).abs() / (1.0 + slope * slope).sqrt()
}

fn segment_distance(point: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let ab = (b.0 - a.0, b.1 - a.1);
    let along = (((point.0 - a.0) * ab.0 + (point.1 - a.1) * ab.1)
        / (ab.0 * ab.0 + ab.1 * ab.1).max(0.0001))
    .clamp(0.0, 1.0);
    (point.0 - a.0 - ab.0 * along).hypot(point.1 - a.1 - ab.1 * along)
}

/// What every pixel of one frame shares.
struct FrameColors {
    light_mode: bool,
    recording: Vec3,
    transcription: Vec3,
    violet: Vec3,
    line: Vec3,
    fill: Vec3,
    rim: Vec3,
    rim_strength: f32,
    glow_strength: f32,
}

impl FrameColors {
    fn new(frame: &HudFrame) -> Self {
        let light_mode = frame.light > 0.5;
        let processing = frame.processing.clamp(0.0, 1.0);
        let post_processing = frame.post_processing.clamp(0.0, 1.0);
        let preparing = frame.preparing.clamp(0.0, 1.0);
        let recording = rotate_hue(
            if light_mode {
                [0.80, 0.16, 0.08]
            } else {
                [0.98, 0.30, 0.16]
            },
            frame.recording_hue_shift,
        );
        let violet = if light_mode {
            [0.42, 0.16, 0.78]
        } else {
            [0.70, 0.50, 1.0]
        };
        let transcription = mix3(
            rotate_hue(
                if light_mode {
                    [0.16, 0.34, 0.80]
                } else {
                    [0.47, 0.64, 1.0]
                },
                frame.transcription_hue_shift,
            ),
            violet,
            post_processing,
        );
        let resting = if light_mode {
            [0.62, 0.60, 0.56]
        } else {
            [0.50, 0.51, 0.54]
        };
        let line = mix3(
            mix3(recording, transcription, processing),
            resting,
            preparing,
        );
        Self {
            light_mode,
            recording,
            transcription,
            violet,
            line,
            fill: if light_mode {
                [0.984, 0.973, 0.945]
            } else {
                [0.047, 0.047, 0.055]
            },
            rim: if light_mode {
                [0.84, 0.80, 0.71]
            } else {
                [1.0; 3]
            },
            rim_strength: if light_mode { 0.9 } else { 0.14 },
            glow_strength: if light_mode { 0.55 } else { 1.0 },
        }
    }
}

/// One pixel at `point`, in the capsule's centered base units (+y down).
fn shade(frame: &HudFrame, colors: &FrameColors, point: (f32, f32), pixel_size: f32) -> Pixel {
    let scale = frame.scale.max(0.001);
    let half_size = (frame.width * 0.5, frame.height * 0.5);
    let radius = frame.height * 0.5;
    let distance = rounded_box(point, half_size, radius);
    let lifecycle_softness = frame.softness.max(0.0);
    // `fwidth` of the distance: one pixel's worth of base units.
    let edge = (pixel_size.max(0.32) + lifecycle_softness * 0.72) / scale;
    let shape = coverage(distance, edge);
    let detail_clarity = (-lifecycle_softness * 0.34).exp2();

    let processing = frame.processing.clamp(0.0, 1.0);
    let post_processing = frame.post_processing.clamp(0.0, 1.0);
    let preparing = frame.preparing.clamp(0.0, 1.0);
    let completion = frame.completion.clamp(0.0, 1.0);
    let recording_flash = frame.recording_flash.clamp(0.0, 1.0) * (1.0 - processing);
    let completion_flash =
        smoothstep(0.0, 0.16, completion) * (1.0 - smoothstep(0.32, 1.0, completion));
    let level = frame
        .average
        .clamp(0.0, 1.0)
        .max(frame.peak.clamp(0.0, 1.0) * 0.6);

    let mut result = Pixel::default();
    let speaking = (1.0 - processing) * (1.0 - preparing);
    let halo = glow(distance, 5.0 + lifecycle_softness) * (0.06 + 0.3 * level) * speaking
        + glow(distance, 6.0 + lifecycle_softness * 0.5) * completion_flash * 0.3
        + glow(distance, 7.0 + lifecycle_softness * 0.5) * recording_flash * 0.45;
    result.composite(colors.line, halo * colors.glow_strength * (1.0 - shape));

    result.composite(
        colors.fill,
        shape * if colors.light_mode { 0.97 } else { 0.94 },
    );
    let rim = coverage(distance.abs() - 0.25, edge);
    result.composite(colors.rim, rim * colors.rim_strength * detail_clarity);
    result.composite(
        colors.recording,
        rim * recording_flash * 0.7 * detail_clarity,
    );

    let cancel_reveal = frame.cancel_reveal.clamp(0.0, 1.0);
    let cancel_hover = frame.cancel_hover.clamp(0.0, 1.0);
    let cancel_pressed = frame.cancel_pressed.clamp(0.0, 1.0);

    let inset = radius * 0.9;
    let start = -half_size.0 + inset;
    let end = half_size.0 - inset - cancel_reveal * 12.0;
    let time = frame.time;
    let rest = 0.5 + 0.5 * (time * 4.0).sin();
    let mut amplitude = mix(0.6 + 4.2 * level, 1.5, processing);
    amplitude = mix(amplitude, 0.35 + 0.25 * rest, preparing);
    amplitude *= 1.0 - smoothstep(0.0, 0.5, completion);
    let speed = mix(mix(5.0, 9.0, processing), 2.0, preparing);
    let frequency = 0.27;
    let stroke_edge = 0.3 / scale;
    let span = smoothstep(start - 0.6, start + 0.6, point.0)
        * (1.0 - smoothstep(end - 0.6, end + 0.6, point.0));
    let lines_visible = shape
        * span
        * detail_clarity
        * (1.0 - smoothstep(0.3, 0.7, completion))
        * if preparing > 0.5 {
            0.5 + 0.3 * rest
        } else {
            1.0
        }
        * (1.0 - frame.silenced.clamp(0.0, 1.0));
    if lines_visible > 0.0 {
        let primary = wave_distance(point, start, end, amplitude, frequency, time * speed);
        let secondary = wave_distance(
            point,
            start,
            end,
            amplitude * 0.7,
            frequency,
            time * speed + 2.2,
        );
        let line_glow = glow(primary, 1.6) * 0.35 + glow(secondary, 1.4) * 0.18;
        result.composite(
            colors.line,
            line_glow * colors.glow_strength * lines_visible * (1.0 - preparing),
        );
        result.composite(
            colors.line,
            coverage(secondary - 0.32, stroke_edge) * 0.55 * lines_visible,
        );
        result.composite(
            colors.line,
            coverage(primary - 0.45, stroke_edge) * lines_visible,
        );
    }

    if cancel_reveal > 0.001 {
        let button_center = (half_size.0 - radius, 0.0);
        let button_scale = mix(0.72, 1.0, cancel_reveal) * mix(1.0, 0.88, cancel_pressed);
        let local = (
            (point.0 - button_center.0) / button_scale.max(0.01),
            (point.1 - button_center.1) / button_scale.max(0.01),
        );
        let disc =
            coverage(local.0.hypot(local.1) - 5.6, edge) * cancel_reveal * shape * detail_clarity;
        let (disc_rest, disc_hot) = if colors.light_mode {
            ([0.11, 0.16, 0.23], [0.82, 0.20, 0.18])
        } else {
            ([1.0; 3], [0.90, 0.28, 0.24])
        };
        let disc_alpha = mix(
            if colors.light_mode { 0.10 } else { 0.14 },
            if colors.light_mode { 0.90 } else { 0.88 },
            cancel_hover,
        );
        result.composite(mix3(disc_rest, disc_hot, cancel_hover), disc * disc_alpha);
        let cross = segment_distance(local, (-2.0, -2.0), (2.0, 2.0)).min(segment_distance(
            local,
            (-2.0, 2.0),
            (2.0, -2.0),
        ));
        let cross_rest = if colors.light_mode {
            [0.18, 0.22, 0.28]
        } else {
            [0.86, 0.87, 0.90]
        };
        let cross_alpha = mix(0.84, 1.0, cancel_hover) * cancel_reveal * shape * detail_clarity;
        result.composite(
            mix3(cross_rest, [1.0; 3], cancel_hover),
            coverage(cross - 0.55, stroke_edge) * cross_alpha,
        );
    }

    if completion > 0.0 {
        let drawn = smoothstep(0.25, 0.75, completion);
        let check = segment_distance(point, (-3.2, 0.2), (-1.0, 2.4)).min(segment_distance(
            point,
            (-1.0, 2.4),
            (3.4, -2.4),
        ));
        result.composite(
            colors.line,
            coverage(check - 0.55, stroke_edge) * drawn * shape * detail_clarity,
        );
    }

    let queued_count = frame.queued_count.min(4.0);
    for index in 0..4 {
        if index as f32 >= queued_count {
            break;
        }
        let center = (frame.width * 0.5 + 10.0 + index as f32 * 3.4, 0.0);
        let dot = coverage((point.0 - center.0).hypot(point.1 - center.1) - 0.68, 0.22);
        let leading_processing = if index == 0 {
            post_processing * frame.capturing.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let color = mix3(colors.transcription, colors.violet, leading_processing);
        result.composite(color, dot * if index == 0 { 0.92 } else { 0.52 });
    }

    if frame.brightness != 1.0 {
        for channel in &mut result.rgb {
            *channel *= frame.brightness;
        }
    }
    let opacity = frame.opacity;
    for channel in &mut result.rgb {
        *channel *= opacity;
    }
    result.a *= opacity;
    result
}

/// Paints `frame` into `pixels`: `width` × `height` premultiplied BGRA,
/// top row first, as `UpdateLayeredWindow` takes them.
pub(crate) fn paint(frame: &HudFrame, width: usize, height: usize, pixels: &mut [u8]) {
    let colors = FrameColors::new(frame);
    let backing_scale = frame.resolution[0] / WINDOW_WIDTH;
    let scale = frame.scale.max(0.001);
    let pixel_size = 1.0 / (backing_scale * scale).max(0.001);
    let opaque_reach = frame.width * 0.5 + 26.0;
    for row in 0..height {
        for column in 0..width {
            let point = (
                (column as f32 + 0.5 - width as f32 * 0.5) / backing_scale / scale,
                (row as f32 + 0.5 - height as f32 * 0.5) / backing_scale / scale,
            );
            let offset = (row * width + column) * 4;
            // Nothing reaches past the glow beside the queue dots.
            if point.0.abs() > opaque_reach {
                pixels[offset..offset + 4].fill(0);
                continue;
            }
            let pixel = shade(frame, &colors, point, pixel_size);
            let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            let alpha = pixel.a.clamp(0.0, 1.0);
            // Premultiplied color never exceeds its alpha.
            let channel = |value: f32| byte(value.min(alpha));
            pixels[offset] = channel(pixel.rgb[2]);
            pixels[offset + 1] = channel(pixel.rgb[1]);
            pixels[offset + 2] = channel(pixel.rgb[0]);
            pixels[offset + 3] = byte(alpha);
        }
    }
}

/// Top-down screen Y coordinate for the overlay window, keeping the visible
/// capsule `gap` pixels away from the chosen work-area edge while leaving the
/// transparent glow margins outside that spacing.
pub(crate) fn window_top(
    position: HudPosition,
    work_top: i32,
    work_bottom: i32,
    window_height: i32,
    capsule_height: i32,
    gap: i32,
) -> i32 {
    let margin = (window_height - capsule_height) / 2;
    let max_gap = (work_bottom - work_top - capsule_height).max(0);
    let gap = gap.clamp(0, max_gap);
    match position {
        HudPosition::Top => work_top + gap - margin,
        HudPosition::Bottom => work_bottom - gap - capsule_height - margin,
    }
}

/// Composites a short centered notice label ("No audio" / "Low audio") in a
/// crisp 5x7 bitmap font directly onto the premultiplied BGRA32 capsule buffer
/// without external font/Pango dependencies.
pub(crate) fn composite_notice_label(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    label: &str,
    ink: [f32; 3],
    alpha: f32,
    pixel_scale: f32,
) {
    let alpha = alpha.clamp(0.0, 1.0);
    if alpha <= 0.0 || width == 0 || height == 0 {
        return;
    }
    let glyphs: Vec<[u8; 7]> = label.chars().map(bitmap_glyph).collect();
    if glyphs.is_empty() {
        return;
    }
    let step = pixel_scale.round().clamp(1.0, 3.0) as usize;
    let char_w = 5 * step;
    let gap_w = step;
    let total_w = glyphs.len() * char_w + glyphs.len().saturating_sub(1) * gap_w;
    let total_h = 7 * step;
    if total_w >= width || total_h >= height {
        return;
    }
    let origin_x = (width - total_w) / 2;
    let origin_y = (height - total_h) / 2;
    let inv = 1.0 - alpha;

    for (idx, rows) in glyphs.iter().enumerate() {
        let gx = origin_x + idx * (char_w + gap_w);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits & (1 << (4 - rx))) == 0 {
                    continue;
                }
                for dy in 0..step {
                    for dx in 0..step {
                        let px = gx + rx * step + dx;
                        let py = origin_y + ry * step + dy;
                        if px >= width || py >= height {
                            continue;
                        }
                        let off = (py * width + px) * 4;
                        let dst_b = pixels[off] as f32 / 255.0;
                        let dst_g = pixels[off + 1] as f32 / 255.0;
                        let dst_r = pixels[off + 2] as f32 / 255.0;
                        let dst_a = pixels[off + 3] as f32 / 255.0;

                        let out_a = (alpha + dst_a * inv).clamp(0.0, 1.0);
                        let out_r = (ink[0] * alpha + dst_r * inv).min(out_a);
                        let out_g = (ink[1] * alpha + dst_g * inv).min(out_a);
                        let out_b = (ink[2] * alpha + dst_b * inv).min(out_a);

                        pixels[off] = (out_b * 255.0).round() as u8;
                        pixels[off + 1] = (out_g * 255.0).round() as u8;
                        pixels[off + 2] = (out_r * 255.0).round() as u8;
                        pixels[off + 3] = (out_a * 255.0).round() as u8;
                    }
                }
            }
        }
    }
}

fn fold_ascii_upper(ch: char) -> char {
    match ch {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'Á' | 'À' | 'Â' | 'Ã' | 'Ä' => 'A',
        'é' | 'è' | 'ê' | 'ë' | 'É' | 'È' | 'Ê' | 'Ë' => 'E',
        'í' | 'ì' | 'î' | 'ï' | 'Í' | 'Ì' | 'Î' | 'Ï' => 'I',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'Ó' | 'Ò' | 'Ô' | 'Õ' | 'Ö' => 'O',
        'ú' | 'ù' | 'û' | 'ü' | 'Ú' | 'Ù' | 'Û' | 'Ü' => 'U',
        'ç' | 'Ç' => 'C',
        'ñ' | 'Ñ' => 'N',
        other => other.to_ascii_uppercase(),
    }
}

fn bitmap_glyph(ch: char) -> [u8; 7] {
    match fold_ascii_upper(ch) {
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1e],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        _ => [0x00; 7],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hud_model::{CAPSULE_HEIGHT, CAPSULE_WIDTH, WINDOW_HEIGHT};

    fn frame() -> HudFrame {
        let mut frame: HudFrame = unsafe { std::mem::zeroed() };
        frame.resolution = [WINDOW_WIDTH * 2.0, WINDOW_HEIGHT * 2.0];
        frame.width = CAPSULE_WIDTH;
        frame.height = CAPSULE_HEIGHT;
        frame.opacity = 1.0;
        frame.scale = 1.0;
        frame.brightness = 1.0;
        frame
    }

    fn render(frame: &HudFrame) -> Vec<u8> {
        let (width, height) = (frame.resolution[0] as usize, frame.resolution[1] as usize);
        let mut pixels = vec![0; width * height * 4];
        paint(frame, width, height, &mut pixels);
        pixels
    }

    fn alpha_at(pixels: &[u8], width: usize, x: usize, y: usize) -> u8 {
        pixels[(y * width + x) * 4 + 3]
    }

    #[test]
    fn the_capsule_is_opaque_inside_and_clear_far_outside() {
        let pixels = render(&frame());
        let width = (WINDOW_WIDTH * 2.0) as usize;
        let height = (WINDOW_HEIGHT * 2.0) as usize;
        assert!(alpha_at(&pixels, width, width / 2, height / 2) > 200);
        assert_eq!(alpha_at(&pixels, width, 2, 2), 0);
        assert_eq!(alpha_at(&pixels, width, width / 2, 2), 0);
    }

    #[test]
    fn opacity_scales_every_pixel_and_colors_stay_premultiplied() {
        let mut faded = frame();
        faded.opacity = 0.0;
        assert!(render(&faded).iter().all(|byte| *byte == 0));
        let pixels = render(&frame());
        for pixel in pixels.chunks(4) {
            assert!(pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3]);
        }
    }

    #[test]
    fn recording_lines_differ_from_a_silenced_capsule() {
        let mut recording = frame();
        recording.average = 0.6;
        recording.time = 0.4;
        let mut silenced = recording;
        silenced.silenced = 1.0;
        assert_ne!(render(&recording), render(&silenced));
    }

    #[test]
    fn hue_rotation_is_identity_at_zero_and_cycles_after_a_turn() {
        let color = [0.98, 0.30, 0.16];
        assert_eq!(rotate_hue(color, 0.0), color);
        let turned = rotate_hue(color, 1.0);
        for channel in 0..3 {
            assert!((turned[channel] - color[channel]).abs() < 0.001);
        }
    }

    #[test]
    fn window_top_positions_capsule_from_either_work_edge() {
        // Window height 96, capsule 24 -> 36px transparent margin above/below.
        assert_eq!(
            window_top(HudPosition::Top, 32, 1080, 96, 24, 12),
            32 + 12 - 36
        );
        assert_eq!(
            window_top(HudPosition::Bottom, 32, 1080, 96, 24, 12),
            1080 - 12 - 24 - 36
        );
    }

    #[test]
    fn notice_label_composites_premultiplied_pixels_inside_capsule() {
        let mut base = render(&frame());
        let before = base.clone();
        let width = (WINDOW_WIDTH * 2.0) as usize;
        let height = (WINDOW_HEIGHT * 2.0) as usize;
        composite_notice_label(
            &mut base,
            width,
            height,
            "Sem áudio",
            [0.1, 0.16, 0.22],
            1.0,
            1.0,
        );
        assert_ne!(base, before);
        for pixel in base.chunks(4) {
            assert!(pixel[0] <= pixel[3] && pixel[1] <= pixel[3] && pixel[2] <= pixel[3]);
        }
    }
}
