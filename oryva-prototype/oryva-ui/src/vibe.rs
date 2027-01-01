//! My Vibe strand field, rendered natively.
//!
//! Faithful port of the drawing model in
//! `src/features/home/ui/MyVibeHero.tsx` for the desktop (non-lite) tier:
//! three composited layers (glow, bloom, silk) of wobbling closed rings built
//! from harmonics, coloured by a rotating conic light function.
//!
//! The web client paints each continuous ring with a conic gradient. Rasterize
//! the whole closed stroke once, then shade its coverage with the original 36
//! interpolated colour stops. Separate round-capped arcs overexposed their
//! joins under additive composition, producing dots and an excessively bright
//! halo, especially on the wide glow stroke. The live layered mode leaves
//! upscaling and source-over composition to Slint instead of baking a full
//! stage-sized RGBA texture each frame.

use std::f32::consts::TAU;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, GradientStop, LineJoin, Paint, PathBuilder,
    Pixmap, PixmapPaint, RadialGradient, SpreadMode, Stroke, Transform,
};

use crate::vibe_blur::{blur, saturate};

const CURVE_POINTS: usize = 72; // desktop tier
const COLOR_SEGMENTS: usize = 36; // desktop gradient stops
const STRANDS: usize = 9; // desktop tier
const BLEED: f32 = 70.0;
const HERO_HEIGHT: f32 = 400.0;
const WHITE: Rgb = Rgb([1.0, 1.0, 1.0]);
const NEUTRAL_PALETTE: [Rgb; 3] = [
    Rgb([1.0, 170.0 / 255.0, 245.0 / 255.0]),
    Rgb([210.0 / 255.0, 40.0 / 255.0, 210.0 / 255.0]),
    Rgb([100.0 / 255.0, 10.0 / 255.0, 150.0 / 255.0]),
];

/// Experimental render strategies for the My Vibe strand field.
///
/// - [`VibeRenderMode::Native`] is the shipped port of the web/native Canvas
///   tier: glow + bloom are rasterized on the CPU at a third of the stage size
///   with a blur, then composited through upscaled copies; the strand field runs
///   at 20 FPS.
/// - [`VibeRenderMode::Retimed`] keeps the `Native` pipeline but runs the strand
///   field at a full 60 FPS cadence.
/// - [`VibeRenderMode::Layered`] (default) submits cropped silk and cached
///   low-resolution soft lighting as independent Slint images.
/// - [`VibeRenderMode::Procedural`] bypasses the dedicated bloom pixmap and adds
///   the soft glow strands straight into the composite image; strands run at 60
///   FPS.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VibeRenderMode {
    Native,
    Retimed,
    Layered,
    Procedural,
}

impl VibeRenderMode {
    /// Strategy selected with `ORYVA_UI_VIBE_RENDER` for offline A/B runs.
    pub fn from_env() -> Self {
        match std::env::var("ORYVA_UI_VIBE_RENDER").as_deref().unwrap_or("layered") {
            "native" | "baseline" | "canvas" => Self::Native,
            "retimed" | "native60" | "fast" => Self::Retimed,
            "procedural" | "optimized" | "direct" => Self::Procedural,
            _ => Self::Layered,
        }
    }

    /// Seconds of animation between two rendered frames.
    pub fn interval(self) -> f32 {
        match self {
            Self::Native => 0.05,
            Self::Retimed | Self::Layered | Self::Procedural => 1.0 / 60.0,
        }
    }

    /// Whether the soft glow strands are added straight into the composite
    /// image instead of through a dedicated blurred intermediate pixmap.
    pub fn bloom_direct(self) -> bool {
        matches!(self, Self::Procedural)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Retimed => "retimed",
            Self::Layered => "layered",
            Self::Procedural => "procedural",
        }
    }
}

#[derive(Clone, Copy)]
struct Rgb([f32; 3]);

fn hsl(h: f32, s: f32, l: f32) -> Rgb {
    let h = h.rem_euclid(360.0);
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let [r, g, b] = if h < 60.0 {
        [c, x, 0.0]
    } else if h < 120.0 {
        [x, c, 0.0]
    } else if h < 180.0 {
        [0.0, c, x]
    } else if h < 240.0 {
        [0.0, x, c]
    } else if h < 300.0 {
        [x, 0.0, c]
    } else {
        [c, 0.0, x]
    };
    Rgb([r + m, g + m, b + m])
}

fn lerp(from: Rgb, to: Rgb, amount: f32) -> Rgb {
    let amount = amount.clamp(0.0, 1.0);
    Rgb([
        from.0[0] + (to.0[0] - from.0[0]) * amount,
        from.0[1] + (to.0[1] - from.0[1]) * amount,
        from.0[2] + (to.0[2] - from.0[2]) * amount,
    ])
}

fn color(rgb: Rgb, alpha: f32) -> Color {
    Color::from_rgba(
        rgb.0[0].clamp(0.0, 1.0),
        rgb.0[1].clamp(0.0, 1.0),
        rgb.0[2].clamp(0.0, 1.0),
        alpha.clamp(0.0, 1.0),
    )
    .unwrap_or(Color::TRANSPARENT)
}

/// `ambientVibePalette` from vibePalette.ts: a slow full-spectrum cycle while
/// no track supplies a cover.
fn ambient_palette(seconds: f32) -> [Rgb; 3] {
    let hue = 285.0 + seconds * 4.0;
    [
        hsl(hue + 12.0, 0.9, 0.82),
        hsl(hue, 0.92, 0.56),
        hsl(hue + 42.0, 0.88, 0.38),
    ]
}

fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let mut h = 0.0;
    if d > 0.0 {
        if max == r {
            h = ((g - b) / d) % 6.0;
        } else if max == g {
            h = (b - r) / d + 2.0;
        } else {
            h = (r - g) / d + 4.0;
        }
        h *= 60.0;
        if h < 0.0 {
            h += 360.0;
        }
    }
    (h, if max > 0.0 { d / max } else { 0.0 }, max)
}

/// `paletteFromPixels` from vibePalette.ts: the two most present vivid hues.
fn palette_from_pixels(rgba: &[u8], width: u32, height: u32) -> [Rgb; 3] {
    cover_palette(rgba, width, height, false)
}

fn cover_palette(rgba: &[u8], width: u32, height: u32, release: bool) -> [Rgb; 3] {
    let mut bins = [0.0f32; 72];
    let mut hue_sum = [0.0f32; 72];
    let mut saturation_sum = [0.0f32; 72];
    let mut opaque = 0usize;
    let step_x = (width / 32).max(1);
    let step_y = (height / 32).max(1);
    let mut y = 0;
    while y < height {
        let mut x = 0;
        while x < width {
            let index = ((y * width + x) * 4) as usize;
            if index + 3 < rgba.len() && rgba[index + 3] >= 128 {
                opaque += 1;
                let (h, s, v) = rgb_to_hsv(
                    rgba[index] as f32 / 255.0,
                    rgba[index + 1] as f32 / 255.0,
                    rgba[index + 2] as f32 / 255.0,
                );
                if s >= 0.08 && v >= 0.06 {
                    let weight = s.powf(1.3) * v.powf(0.8);
                    let bin = ((h / 5.0) as usize).min(71);
                    bins[bin] += weight;
                    hue_sum[bin] += h * weight;
                    saturation_sum[bin] += s * weight;
                }
            }
            x += step_x;
        }
        y += step_y;
    }
    let mut ranked: Vec<(usize, f32)> = bins.iter().copied().enumerate()
        .filter(|(_, weight)| *weight > 0.0)
        .collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
    if ranked.is_empty() {
        if release {
            return [Rgb([0.63, 0.84, 1.]), Rgb([1., 0.96, 0.91]), Rgb([0.8, 0.68, 1.])];
        }
        return if opaque > 0 {
            [Rgb([245.0 / 255.0, 245.0 / 255.0, 250.0 / 255.0]),
             Rgb([155.0 / 255.0, 155.0 / 255.0, 168.0 / 255.0]),
             Rgb([55.0 / 255.0, 55.0 / 255.0, 68.0 / 255.0])]
        } else {
            NEUTRAL_PALETTE
        };
    }
    let main = hue_sum[ranked[0].0] / ranked[0].1;
    let hue_distance = |a: f32, b: f32| (a - b).abs().min(360.0 - (a - b).abs());
    let second = ranked.iter().skip(1)
        .map(|(bin, weight)| (hue_sum[*bin] / *weight, hue_distance(hue_sum[*bin] / *weight, main)))
        .find(|(_, distance)| *distance >= 25.0)
        .map_or((main + 28.0) % 360.0, |(hue, _)| hue);
    let saturation = {
        let mean = saturation_sum[ranked[0].0] / ranked[0].1;
        (mean * 1.1).clamp(0.3, 0.96)
    };
    if release {
        let third = ranked.iter().map(|(i, weight)| hue_sum[*i] / *weight)
            .find(|h| hue_distance(*h, main) >= 25. && hue_distance(*h, second) >= 25.)
            .unwrap_or_else(|| {
                let left = (main + 318.) % 360.;
                if hue_distance(left, second) >= 25. { left } else { main + 42. }
            });
        let s = saturation.max(0.65);
        return [hsl(third, s, 0.78), hsl(main, s, 0.72), hsl(second, s, 0.76)];
    }
    [
        hsl(main + 12.0, saturation, 0.82),
        hsl(main, saturation, 0.56),
        hsl(second, saturation * 0.95, 0.48),
    ]
}

pub(crate) fn release_palette(image: Image) -> crate::ReleasePalette {
    let pixels = image.to_rgba8().unwrap_or_else(|| SharedPixelBuffer::new(0, 0));
    let [start, middle, end] = cover_palette(pixels.as_bytes(), pixels.width(), pixels.height(), true)
        .map(|rgb| {
            let [r, g, b] = rgb.0.map(|v| (v * 255.).round() as u8);
            slint::Color::from_rgb_u8(r, g, b)
        });
    crate::ReleasePalette { start, middle, end }
}

#[test]
fn release_palette_three_hues() {
    let rgb = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255];
    let colors = cover_palette(&rgb, 3, 1, true);
    for channel in 0..3 {
        assert!(colors.iter().any(|c| c.0[channel] > 0.95 && c.0[(channel+1)%3] < 0.65));
    }
    for pixel in [[128,128,128,255], [255,0,0,255]] {
        let [a,b,c] = cover_palette(&pixel, 1, 1, true);
        assert!(a.0 != b.0 && b.0 != c.0 && a.0 != c.0);
    }
}

/// The conic light function: two slowly rotating lobes, exactly the stop
/// weights from the original `lit()`.
fn light_stop(angle: f32, time: f32) -> f32 {
    let first_center = -1.9 + (time * 0.23).sin() * 0.7;
    let second_center = 1.3 + (time * 0.19).cos() * 0.8;
    let first = (angle - first_center).cos().max(0.0);
    let second = (angle - second_center).cos().max(0.0);
    0.12 + 0.88 * (first * first).max(0.85 * second * second * second)
}

pub struct VibeRenderer {
    pixmap: Pixmap,
    glow: Pixmap,
    bloom: Pixmap,
    scratch: Pixmap,
    stroke_mask: Pixmap,
    silk_angles: Vec<u16>,
    soft_angles: Vec<u16>,
    upscale_x: Vec<(usize, usize, u32)>,
    upscale_y: Vec<(usize, usize, u32)>,
    glow_age: u32,
    mode: VibeRenderMode,
    frame_interval: f32,
    accumulator: f32,
    phase: f32,
    width: u32,
    height: u32,
    logical_width: f32,
    sidebar_bleed: f32,
    logical_height: f32,
    quality: f32,
    time: f32,
    seconds: f32,
    bass: f32,
    pulse: f32,
    playing: bool,
    palette: [Rgb; 3],
    target_palette: [Rgb; 3],
    mood_palette: Option<[Rgb; 3]>,
    has_track: bool,
    playback_active: bool,
    peak: f32,
    level: f32,
    motion: f32,
}

impl VibeRenderer {
    pub fn new() -> Self {
        let mut renderer = Self::unallocated();
        renderer.resize(916.0, 470.0);
        renderer
    }

    // The live worker may start on a different page or with a different stage
    // size. Only the standalone comparison renderer needs the reference size.
    fn unallocated() -> Self {
        let mut renderer = Self {
            pixmap: Pixmap::new(4, 4).unwrap(),
            glow: Pixmap::new(4, 4).unwrap(),
            bloom: Pixmap::new(4, 4).unwrap(),
            scratch: Pixmap::new(4, 4).unwrap(),
            stroke_mask: Pixmap::new(4, 4).unwrap(),
            silk_angles: Vec::new(),
            soft_angles: Vec::new(),
            upscale_x: Vec::new(),
            upscale_y: Vec::new(),
            glow_age: 0,
            mode: VibeRenderMode::from_env(),
            frame_interval: 0.05,
            accumulator: 0.0,
            phase: 0.0,
            width: 4,
            height: 4,
            logical_width: 916.0,
            sidebar_bleed: 0.0,
            logical_height: 470.0,
            quality: 1.0,
            time: 0.0,
            seconds: 0.0,
            bass: 0.0,
            pulse: 0.0,
            playing: false,
            palette: ambient_palette(0.0),
            target_palette: ambient_palette(0.0),
            mood_palette: None,
            has_track: false,
            playback_active: false,
            peak: 0.35,
            level: 0.0,
            motion: 1.0,
        };
        renderer.frame_interval = renderer.mode.interval();
        renderer
    }

    pub fn set_mode(&mut self, mode: VibeRenderMode) {
        if self.mode != mode {
            self.mode = mode;
            self.frame_interval = mode.interval();
            self.accumulator = 0.0;
            self.glow_age = 0;
        }
    }

    pub fn phase(&self) -> f32 {
        self.phase
    }

    /// Size of the stage in logical pixels.
    pub fn resize(&mut self, logical_width: f32, logical_height: f32) -> bool {
        self.resize_with_quality(logical_width, logical_height, 1.0)
    }

    fn resize_with_quality(&mut self, logical_width: f32, logical_height: f32, quality: f32) -> bool {
        self.resize_stage(logical_width, logical_height, quality, 0.0, 1.0)
    }

    fn resize_stage(&mut self, logical_width: f32, logical_height: f32, quality: f32, bleed: f32, density: f32) -> bool {
        let logical_width = logical_width.round().max(1.0);
        let logical_height = logical_height.round().max(1.0);
        let bleed = bleed.round().clamp(0.0, logical_width - 1.0);
        let scale = (1920.0 / logical_width).min(1200.0 / logical_height).min(density);
        let width = (logical_width * scale).round().max(1.0) as u32;
        let height = (logical_height * scale).round().max(1.0) as u32;
        if self.width == width && self.height == height && self.logical_width == logical_width && self.logical_height == logical_height && self.quality == quality && self.sidebar_bleed == bleed {
            return false;
        }
        self.sidebar_bleed = bleed;
        self.logical_width = logical_width;
        self.logical_height = logical_height;
        self.quality = quality;
        // Keep the 1.4px cores sharp on expanded desktop stages as well.
        // Keep thin strokes on the same pixel grid at every load tier.
        // Only the blurred glow and bloom can tolerate adaptive downsampling.
        self.width = width;
        self.height = height;
        let soft_scale = 0.6_f32.min(scale) * quality;
        let soft_width = (self.logical_width * soft_scale).round().max(1.0) as u32;
        let soft_height = (self.logical_height * soft_scale).round().max(1.0) as u32;
        self.pixmap = Pixmap::new(self.width, self.height).unwrap();
        self.glow = Pixmap::new(soft_width, soft_height).unwrap();
        self.bloom = Pixmap::new(soft_width, soft_height).unwrap();
        self.scratch = Pixmap::new(soft_width, soft_height).unwrap();
        self.stroke_mask = Pixmap::new(self.width, self.height).unwrap();
        let cx = (logical_width + bleed) / 2.0;
        let cy = BLEED + (logical_height - BLEED).max(1.0) / 2.0;
        self.silk_angles = conic_angles(self.width, self.height, self.width as f32 / logical_width, cx, cy);
        self.soft_angles = conic_angles(soft_width, soft_height, soft_width as f32 / logical_width, cx, cy);
        self.upscale_x = bilinear_axis(soft_width as usize, self.width as usize);
        self.upscale_y = bilinear_axis(soft_height as usize, self.height as usize);
        self.glow_age = 0;
        true
    }

    pub fn trigger_like(&mut self) {
        self.pulse = 1.0;
    }

    pub fn set_mood(&mut self, mood: crate::vibe_taste::Mood) {
        use crate::vibe_taste::Mood;
        let rgb = |r: u8, g: u8, b: u8| Rgb([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]);
        self.mood_palette = match mood {
            Mood::Any => None,
            Mood::Energetic => Some([rgb(255, 150, 120), rgb(255, 40, 60), rgb(150, 0, 50)]),
            Mood::Happy => Some([rgb(255, 240, 120), rgb(255, 176, 0), rgb(200, 80, 0)]),
            Mood::Calm => Some([rgb(210, 240, 232), rgb(120, 170, 160), rgb(50, 80, 84)]),
            Mood::Sad => Some([rgb(170, 175, 255), rgb(90, 70, 255), rgb(50, 20, 160)]),
        };
    }

    pub fn tick(&mut self, dt: f32, playing: bool, levels: Option<(f32, f32)>) -> bool {
        self.playing = playing;
        let dt = dt.clamp(0.0, 0.05);
        self.seconds += dt;
        self.accumulator += dt;
        if self.accumulator < self.frame_interval {
            return false;
        }
        let interval = self.frame_interval;
        let remainder = self.accumulator % interval;
        let elapsed = (self.accumulator - remainder).min(0.1);
        self.accumulator = remainder;
        self.step(elapsed, levels)
    }

    fn step(&mut self, dt: f32, levels: Option<(f32, f32)>) -> bool {
        self.phase += dt;
        let (raw, level) = if self.playing {
            // Silence from a working decoder is data, not a missing analyser.
            levels.unwrap_or_default()
        } else { (0.0, 0.0) };
        self.peak = raw.max(self.peak * 0.5_f32.powf(dt / 4.0));
        let target = if self.peak > 0.02 { raw / self.peak } else { 0.0 };
        let speed = if target > self.bass { 18.0 } else { 5.0 };
        self.bass += (target - self.bass) * (dt * speed).min(1.0);
        self.level += ((level * 2.2).min(1.0) - self.level) * (dt * 6.0).min(1.0);
        self.time += dt * (0.8 + self.level * 1.4) * self.motion;
        let ambient = !self.has_track || !self.playback_active;
        let target = self.mood_palette.unwrap_or_else(|| if ambient { ambient_palette(self.seconds) } else { self.target_palette });
        self.pulse *= (-dt * 2.6).exp();
        let blend = (dt * 2.5).min(1.0);
        for i in 0..3 {
            self.palette[i] = lerp(self.palette[i], target[i], blend);
        }
        true
    }

    fn render_pixels(&mut self) -> SharedPixelBuffer<Rgba8Pixel> {
        self.draw();
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(self.pixmap.data(), self.width, self.height)
    }

    fn draw(&mut self) {
        self.draw_layers();
        // Keep the software compositor for reference captures and rollback.
        let composite_started = std::time::Instant::now();
        if self.mode == VibeRenderMode::Native {
            let behind = PixmapPaint {
                blend_mode: BlendMode::DestinationOver,
                quality: FilterQuality::Bilinear,
                ..PixmapPaint::default()
            };
            let upscale = Transform::from_scale(
                self.width as f32 / self.glow.width() as f32,
                self.height as f32 / self.glow.height() as f32,
            );
            for layer in [&self.bloom, &self.glow] {
                self.pixmap.draw_pixmap(0, 0, layer.as_ref(), &behind, upscale, None);
            }
        } else {
            let soft = if self.mode.bloom_direct() { &self.glow } else { &self.scratch };
            bilinear_behind(&mut self.pixmap, soft, &self.upscale_x, &self.upscale_y);
        }
        if std::env::var("ORYVA_UI_VIBE_SECTIONS").is_ok() {
            println!("VIBE_SECTION composite us={}", composite_started.elapsed().as_micros());
        }
    }

    fn draw_layers(&mut self) -> bool {
        self.pixmap.fill(Color::TRANSPARENT);
        let scale = self.width as f32 / self.logical_width;
        let transform = Transform::from_scale(scale, scale);
        let soft_scale = self.glow.width() as f32 / self.logical_width;
        let soft_transform = Transform::from_scale(soft_scale, soft_scale);
        let w = self.logical_width;
        let h = self.logical_height;
        // MyVibeHero: the canvases extend under the sidebar, but the control
        // group (and consequently the ring) stays centred in the content.
        let cx = (w + self.sidebar_bleed) / 2.0;
        let hero_height = (h - BLEED).max(1.0);
        let cy = BLEED + hero_height / 2.0;
        let cap = if hero_height > HERO_HEIGHT + 50.0 { 440.0 } else { 280.0 };
        let radius = ((w - self.sidebar_bleed) * 0.4).min(hero_height * 0.42).min(cap);
        let b = self.bass * self.motion + self.pulse * 0.9;
        let r = radius * (1.0 + self.pulse * 0.07);
        let [hi, main, deep] = self.palette;

        let sections = std::env::var("ORYVA_UI_VIBE_SECTIONS").is_ok();
        let mut lap = std::time::Instant::now();
        let report = |name: &str, lap: &mut std::time::Instant| {
            if sections {
                println!("VIBE_SECTION {name} us={}", lap.elapsed().as_micros());
                *lap = std::time::Instant::now();
            }
        };

        // ---- glow layer: coloured light around a dark centre -------------
        // During playback and like pulses all three layers must use the
        // same radius. Reuse lighting only during the slow idle drift.
        let refresh_soft_layers = self.playing || self.pulse > 0.02 || self.glow_age % 2 == 0;
        if refresh_soft_layers {
            self.glow.fill(Color::TRANSPARENT);
            self.bloom.fill(Color::TRANSPARENT);
            let stage = tiny_skia::Rect::from_xywh(0.0, 0.0, w, h).unwrap();
            Self::radial(&mut self.glow, cx, cy, r * 3.2, stage, soft_transform, BlendMode::SourceOver, vec![
                GradientStop::new(0.1875, color(main, 1.0)),
                GradientStop::new(0.390625, color(main, 0.8 + self.pulse * 0.2)),
                GradientStop::new(0.634375, color(deep, 0.55)),
                GradientStop::new(1.0, color(deep, 0.0)),
            ]);
            for i in 0..3 {
                let a = self.time * (0.18 + i as f32 * 0.07) + i as f32 * 2.1;
                let px = cx + a.cos() * r * (1.25 + 0.25 * (self.time * 0.3 + i as f32).sin());
                let py = cy + a.sin() * r * (1.05 + 0.2 * (self.time * 0.27 + i as f32).cos());
                let patch = tiny_skia::Rect::from_xywh(px - r, py - r, 2.0 * r, 2.0 * r).unwrap();
                Self::radial(&mut self.glow, px, py, r * 0.9, patch, soft_transform, BlendMode::Plus, vec![
                    GradientStop::new(0.0, color(hi, 0.5 + b * 0.25)),
                    GradientStop::new(1.0, color(hi, 0.0)),
                ]);
            }
            let points = Self::strand_path(cx, cy, r * 1.02, self.time + 0.6, b);
            Self::stroke_lit(&mut self.glow, &mut self.scratch, &self.soft_angles, &points, r * 0.34, self.time, main, hi, 1.0, 1.0, soft_transform);
            if self.pulse > 0.02 {
                let wave = Self::strand_path(cx, cy, r * (1.1 + (1.0 - self.pulse) * 0.6), self.time, 0.0);
                let mut paint = Paint::default();
                paint.set_color(color(hi, self.pulse));
                paint.blend_mode = BlendMode::Plus;
                paint.anti_alias = true;
                self.glow.stroke_path(&wave, &paint, &Stroke {
                    width: r * 0.18, line_join: LineJoin::Round, ..Stroke::default()
                }, soft_transform, None);
            }
            let center = Self::strand_path(cx, cy, r * 0.92, self.time, b);
            let mut paint = Paint::default();
            paint.set_color(color(Rgb([0.0; 3]), 0.97));
            paint.blend_mode = BlendMode::DestinationOut;
            paint.anti_alias = true;
            self.glow.fill_path(&center, &paint, FillRule::Winding, soft_transform, None);
            // Two box filters have lower variance than a CSS Gaussian at the same
            // radius; use sqrt(3/2) times sigma to match the browser blur.
            blur(&mut self.glow, &mut self.scratch, (24.5 * soft_scale).round() as usize);
            saturate(&mut self.glow, 1.4);
            mask_bottom(&mut self.glow);
        }
        self.glow_age = self.glow_age.wrapping_add(1);
        report("glow", &mut lap);

        // ---- bloom + silk -------------------------------------------------
        for i in 0..STRANDS {
            let t = self.time + i as f32 * 0.31;
            let spread = (i as f32 / (STRANDS - 1) as f32).powf(1.35);
            let strand_r = r * (0.93 + spread * 0.42);
            let ox = cx + (self.time * 0.45 + i as f32 * 1.7).sin() * r * 0.035;
            let oy = cy + (self.time * 0.38 + i as f32 * 1.3).cos() * r * 0.025;
            let fade = 1.0 - spread * 0.72;
            let thick = if i % 3 == 0 { 1.6 } else { 1.0 };
            // Width and raster scale vary, but bloom and both silk passes
            // share the same closed quadratic path and control bounds.
            let points = Self::strand_path(ox, oy, strand_r, t, b);
            if self.mode.bloom_direct() {
                // Optimized composite: add the soft glow strand straight into
                // the frame image instead of routing it through a blurred
                // intermediate pixmap.
                Self::stroke_lit(&mut self.pixmap, &mut self.stroke_mask, &self.silk_angles, &points, 14.0 * thick, t, main, hi, 0.6, 0.95 * fade, transform);
            } else if refresh_soft_layers {
                Self::stroke_lit(&mut self.bloom, &mut self.scratch, &self.soft_angles, &points, 14.0 * thick, t, main, hi, 0.6, 0.95 * fade, soft_transform);
            }
            Self::stroke_lit(&mut self.pixmap, &mut self.stroke_mask, &self.silk_angles, &points, 3.2 * thick, t, main, hi, 1.0, 0.9 * fade, transform);
            Self::stroke_lit(&mut self.pixmap, &mut self.stroke_mask, &self.silk_angles, &points, 1.4 * thick, t, hi, WHITE, 1.0, 0.95 * fade, transform);
        }
        report("strands", &mut lap);
        if !self.mode.bloom_direct() && refresh_soft_layers {
            blur(&mut self.bloom, &mut self.scratch, (11.0 * soft_scale).round() as usize);
            saturate(&mut self.bloom, 1.3);
            mask_bottom(&mut self.bloom);
        }
        // The CSS mask applies to each of the three canvases before they are
        // composited. Fading the already-composited image makes a visible band.
        smooth_strands(&mut self.pixmap, &mut self.stroke_mask);
        mask_bottom(&mut self.pixmap);
        // Soft textures have the same size and individually applied masks.
        // Reuse the scratch buffer; it remains untouched on silk-only frames.
        if refresh_soft_layers && !self.mode.bloom_direct() && self.mode != VibeRenderMode::Native {
            self.scratch.data_mut().copy_from_slice(self.bloom.data());
            blend_behind(self.scratch.data_mut(), self.glow.data());
        }
        report("soft-combine", &mut lap);
        refresh_soft_layers
    }

    fn render_live(&mut self, force_soft: bool) -> FramePixels {
        if self.mode != VibeRenderMode::Layered {
            return FramePixels {
                silk: self.render_pixels(),
                soft: if force_soft { SoftUpdate::Clear } else { SoftUpdate::Keep },
                bounds: [0.0, 0.0, 1.0, 1.0],
            };
        }
        let refreshed = self.draw_layers();
        let (silk, bounds) = crop_silk(&self.pixmap);
        let soft = if refreshed || force_soft {
            SoftUpdate::Replace(SharedPixelBuffer::clone_from_slice(
                self.scratch.data(), self.scratch.width(), self.scratch.height(),
            ))
        } else {
            SoftUpdate::Keep
        };
        FramePixels { silk, soft, bounds }
    }

    pub fn save_comparison_frame(
        &mut self,
        path: &std::path::Path,
        time: f32,
        bass: f32,
        pulse: f32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.time = time;
        self.bass = bass;
        self.pulse = pulse;
        self.glow_age = 0;
        // The web comparison harness draws with DEFAULT_VIBE_PALETTE.
        self.palette = [
            Rgb([1.0, 227.0 / 255.0, 154.0 / 255.0]),
            Rgb([1.0, 138.0 / 255.0, 31.0 / 255.0]),
            Rgb([234.0 / 255.0, 61.0 / 255.0, 47.0 / 255.0]),
        ];
        self.draw();
        self.pixmap.save_png(path)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn radial(
        target: &mut Pixmap,
        cx: f32,
        cy: f32,
        end: f32,
        rect: tiny_skia::Rect,
        transform: Transform,
        blend: BlendMode,
        stops: Vec<GradientStop>,
    ) {
        let mut paint = Paint::default();
        let shader = RadialGradient::new(
            (cx, cy).into(),
            (cx, cy).into(),
            end,
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        );
        if let Some(shader) = shader {
            paint.shader = shader;
            paint.blend_mode = blend;
            target.fill_rect(rect, &paint, transform, None);
        }
    }

    fn strand(cx: f32, cy: f32, radius: f32, t: f32, bass: f32) -> [(f32, f32); CURVE_POINTS] {
        let phase3 = t * 0.9;
        let phase5 = 1.1 - t * 1.3;
        let phase2 = t * 0.5 + 2.4;
        std::array::from_fn(|i| {
            let angle = i as f32 / CURVE_POINTS as f32 * TAU;
            let distance = radius
                * (1.0
                    + bass * 0.07
                    + 0.06 * (3.0 * angle + phase3).sin()
                    + 0.045 * (5.0 * angle + phase5).sin()
                    + 0.03 * (2.0 * angle + phase2).sin());
            (cx + angle.cos() * distance, cy + angle.sin() * 0.9 * distance)
        })
    }

    fn strand_path(cx: f32, cy: f32, radius: f32, t: f32, bass: f32) -> tiny_skia::Path {
        let points = Self::strand(cx, cy, radius, t, bass);
        let n = points.len();
        let mut builder = PathBuilder::new();
        let start = midpoint(points[n - 1], points[0]);
        builder.move_to(start.0, start.1);
        for i in 0..n {
            let next = (i + 1) % n;
            let control = points[i];
            let end = midpoint(points[i], points[next]);
            builder.quad_to(control.0, control.1, end.0, end.1);
        }
        builder.close();
        builder.finish().unwrap()
    }

    /// Rasterize a closed stroke once. Interpolate the conic colour in
    /// premultiplied sRGB, exactly once for each covered pixel.
    #[allow(clippy::too_many_arguments)]
    fn stroke_lit(
        target: &mut Pixmap,
        mask: &mut Pixmap,
        angles: &[u16],
        path: &tiny_skia::Path,
        width: f32,
        time: f32,
        from: Rgb,
        to: Rgb,
        amount: f32,
        alpha: f32,
        transform: Transform,
    ) {
        // Only visit the stroke's bounding rectangle, and calculate the
        // angular shade only on pixels actually covered by the rasterizer.
        let sx = transform.sx;
        let sy = transform.sy;
        let pad = width / 2.0 + 3.0 / sx.min(sy);
        let bounds = path.bounds();
        let (x0, y0, x1, y1) = (bounds.left(), bounds.top(), bounds.right(), bounds.bottom());
        let tw = target.width() as usize;
        let th = target.height() as usize;
        let left = (((x0 - pad) * sx).floor() as usize).min(tw);
        let right = (((x1 + pad) * sx).ceil() as usize).min(tw);
        let top = (((y0 - pad) * sy).floor() as usize).min(th);
        let bottom = (((y1 + pad) * sy).ceil() as usize).min(th);
        if left >= right || top >= bottom { return; }
        // Each quadratic lies inside the hull of its three points. Bound the
        // padded hulls per horizontal band, separately for the two halves of
        // the ring. This skips the empty centre without approximating curves
        // or changing coverage. strand_path emits move + 72 quads + close.
        const BAND: usize = 8;
        let middle = (left + right) / 2;
        let mut bands = vec![[middle..left, right..middle]; (bottom - top).div_ceil(BAND)];
        debug_assert_eq!(path.points().len(), 1 + 2 * CURVE_POINTS);
        for quad in path.points().windows(3).step_by(2) {
            let [a, b, c] = quad else { unreachable!() };
            let x0 = (((a.x.min(b.x).min(c.x) - pad) * sx).floor() as usize).clamp(left, right);
            let x1 = (((a.x.max(b.x).max(c.x) + pad) * sx).ceil() as usize).clamp(left, right);
            let y0 = (((a.y.min(b.y).min(c.y) - pad) * sy).floor() as usize).clamp(top, bottom);
            let y1 = (((a.y.max(b.y).max(c.y) + pad) * sy).ceil() as usize).clamp(top, bottom);
            for [l, r] in &mut bands[(y0-top)/BAND..(y1-top).div_ceil(BAND)] {
                if x0 < middle {
                    l.start = l.start.min(x0);
                    l.end = l.end.max(x1.min(middle));
                }
                if x1 > middle {
                    r.start = r.start.min(x0.max(middle));
                    r.end = r.end.max(x1);
                }
            }
        }
        let spans = || (top..bottom).flat_map(|y| {
            bands[(y-top)/BAND].iter().filter(|s| !s.is_empty())
                .map(move |s| (y * tw + s.start, y * tw + s.end))
        });
        {
            let pixels = mask.data_mut();
            for (start, end) in spans() {
                pixels[start*4..end*4].fill(0);
            }
        }
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        mask.stroke_path(path, &paint, &Stroke {
            width, line_join: LineJoin::Round, ..Stroke::default()
        }, transform, None);

        let stops: [[f32; 4]; COLOR_SEGMENTS + 1] = std::array::from_fn(|i| {
            let k = light_stop(i as f32 / COLOR_SEGMENTS as f32 * TAU, time);
            let mixed = lerp(from, to, k * amount);
            let a = (alpha * k).clamp(0.0, 1.0);
            [mixed.0[0] * a, mixed.0[1] * a, mixed.0[2] * a, a]
        });
        let mask_pixels = mask.data();
        let dst = target.data_mut();
        for (start, end) in spans() {
            // Rings occupy a thin fraction of their bounding rectangle. Test
            // eight transparent pixels together before doing any shading.
            // The cleared, premultiplied white mask is zero iff coverage is zero.
            for ((mask_block, dst_block), angle_block) in mask_pixels[start*4..end*4]
                .chunks(32).zip(dst[start*4..end*4].chunks_mut(32))
                .zip(angles[start..end].chunks(8))
            {
                if mask_block == &([0u8; 32])[..mask_block.len()] { continue; }
                for ((mask_pixel, dst_pixel), &angle) in mask_block.chunks_exact(4)
                    .zip(dst_block.chunks_exact_mut(4)).zip(angle_block)
                {
                    let coverage = mask_pixel[3];
                    if coverage == 0 { continue; }
                    // The conic centre is invariant during an animation.
                    let angle = angle as usize;
                    let first = angle / 256;
                    let fraction = (angle % 256) as f32 / 256.0;
                    for c in 0..4 {
                        let value = stops[first][c] + (stops[first + 1][c] - stops[first][c]) * fraction;
                        dst_pixel[c] = dst_pixel[c].saturating_add((value * coverage as f32).round() as u8);
                    }
                }
            }
        }
    }
}

/// Exclude transparent stage margins from the hot texture. Include a one-pixel
/// transparent border so linear filtering at the crop edges matches the full
/// texture. Bounds are normalized to the exact raster dimensions, not logical
/// coordinates, so adaptive raster quality and resize keep the same alignment.
fn crop_silk(pixmap: &Pixmap) -> (SharedPixelBuffer<Rgba8Pixel>, [f32; 4]) {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    let stride = w * 4;
    let mut left = w;
    let mut right = 0;
    let mut top = h;
    let mut bottom = 0;
    for (y, row) in pixmap.data().chunks_exact(stride).enumerate() {
        // Premultiplied transparent margins are all zero. Skip a cache line
        // at a time, then resolve both edges to the exact original pixel.
        let skip = row.chunks_exact(64).take_while(|block| **block == [0; 64]).count() * 64;
        if skip == row.len() { continue; }
        let tail = &row[skip..];
        if let Some(first) = tail.chunks_exact(4).position(|p| p[3] != 0) {
            let first = skip / 4 + first;
            let trailing = tail.rchunks_exact(64).take_while(|block| **block == [0; 64]).count() * 64;
            let edge = w - trailing / 4;
            let last = row[first * 4..edge * 4].chunks_exact(4)
                .rposition(|p| p[3] != 0).expect("first pixel is covered") + first;
            left = left.min(first);
            right = right.max(last + 1);
            top = top.min(y);
            bottom = y + 1;
        }
    }
    if bottom == 0 {
        return (SharedPixelBuffer::clone_from_slice(&[0u8; 4], 1, 1),
            [0.0, 0.0, 0.0, 0.0]);
    }
    left = left.saturating_sub(1);
    top = top.saturating_sub(1);
    right = (right + 1).min(w);
    bottom = (bottom + 1).min(h);
    let cw = right - left;
    let ch = bottom - top;
    let pixels = if cw == w {
        SharedPixelBuffer::clone_from_slice(&pixmap.data()[top * stride..bottom * stride], cw as u32, ch as u32)
    } else {
        let mut packed = SharedPixelBuffer::<Rgba8Pixel>::new(cw as u32, ch as u32);
        let rows = pixmap.data()[top * stride..bottom * stride].chunks_exact(stride);
        for (dst, row) in packed.make_mut_bytes().chunks_exact_mut(cw * 4).zip(rows) {
            dst.copy_from_slice(&row[left * 4..right * 4]);
        }
        packed
    };
    (pixels, [left as f32 / w as f32, top as f32 / h as f32,
        cw as f32 / w as f32, ch as f32 / h as f32])
}

/// Centre-aligned, edge-clamped bilinear coordinates. Computed on resize only.
fn bilinear_axis(source: usize, target: usize) -> Vec<(usize, usize, u32)> {
    (0..target).map(|i| {
        let q = ((i as f64 + 0.5) * source as f64 / target as f64 - 0.5)
            .clamp(0.0, (source - 1) as f64);
        let lo = q.floor() as usize;
        (lo, (lo + 1).min(source - 1), ((q - lo as f64) * 256.0).round() as u32)
    }).collect()
}

#[inline]
fn over_behind(dst: &mut [u8], src: &[u8]) {
    let inv = 255 - dst[3] as u32;
    for c in 0..4 {
        dst[c] = dst[c].saturating_add(((src[c] as u32 * inv + 127) / 255) as u8);
    }
}

fn blend_behind(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        over_behind(d, s);
    }
}

fn resample_row(source: &[u8], target: &mut [[u8; 4]], xs: &[(usize, usize, u32)]) {
    for (dst, &(x0, x1, fx)) in target.iter_mut().zip(xs) {
        let a = &source[x0*4..x0*4+4];
        let b = &source[x1*4..x1*4+4];
        *dst = std::array::from_fn(|c|
            ((a[c] as u32 * (256-fx) + b[c] as u32 * fx + 128) >> 8) as u8);
    }
}

fn bilinear_behind(target: &mut Pixmap, source: &Pixmap,
                   xs: &[(usize, usize, u32)], ys: &[(usize, usize, u32)]) {
    let stride = source.width() as usize * 4;
    let tw = target.width() as usize * 4;
    let pixels = source.data();
    // Upscale is separable. Consecutive output scanlines share the same
    // source rows; cache only two horizontal rows instead of a texture.
    let mut a = vec![[0u8;4]; xs.len()];
    let mut b = a.clone();
    let (mut cached0, mut cached1) = (usize::MAX, usize::MAX);
    for (row, &(y0, y1, fy)) in target.data_mut().chunks_exact_mut(tw).zip(ys) {
        if y0 != cached0 {
            if y0 == cached1 {
                std::mem::swap(&mut a, &mut b);
                std::mem::swap(&mut cached0, &mut cached1);
            } else {
                resample_row(&pixels[y0*stride..(y0+1)*stride], &mut a, xs);
                cached0 = y0;
            }
        }
        if y1 != cached1 {
            resample_row(&pixels[y1*stride..(y1+1)*stride], &mut b, xs);
            cached1 = y1;
        }
        for ((dst, p), q) in row.chunks_exact_mut(4).zip(&a).zip(&b) {
            if dst[3] == 255 { continue; }
            let sample: [u8; 4] = std::array::from_fn(|c|
                ((p[c] as u32 * (256-fy) + q[c] as u32 * fy + 128) >> 8) as u8);
            over_behind(dst, &sample);
        }
    }
}

// The per-pixel lookup costs two bytes per texel, and is rebuilt only on
// resize. Quantize the conic stop fraction to 1/256; colour error < 1 byte.
fn conic_angles(width: u32, height: u32, scale: f32, cx: f32, cy: f32) -> Vec<u16> {
    let count = COLOR_SEGMENTS * 256;
    let mut result = Vec::with_capacity(width as usize * height as usize);
    for y in 0..height {
        let dy = (y as f32 + 0.5) / scale - cy;
        for x in 0..width {
            let dx = (x as f32 + 0.5) / scale - cx;
            let position = dy.atan2(dx).rem_euclid(TAU) * (count as f32 / TAU);
            result.push((position as usize).min(count - 1) as u16);
        }
    }
    result
}


// Soften single-pixel steps after overlapping strands have been composited.
// The stroke mask is disposable here; filter premultiplied RGBA together.
fn smooth_strands(layer: &mut Pixmap, scratch: &mut Pixmap) {
    let stride = layer.width() as usize * 4;
    if stride < 12 || layer.height() < 3 { return; }
    let src = layer.data();
    let dst = scratch.data_mut();
    dst[..stride].copy_from_slice(&src[..stride]);
    let last = src.len() - stride;
    dst[last..].copy_from_slice(&src[last..]);
    for row in (stride..last).step_by(stride) {
        let end = row + stride;
        dst[row..row+4].copy_from_slice(&src[row..row+4]);
        dst[end-4..end].copy_from_slice(&src[end-4..end]);
        for i in row+4..end-4 {
            let neighbors = src[i-4] as u16 + src[i+4] as u16
                + src[i-stride] as u16 + src[i+stride] as u16;
            dst[i] = ((6 * src[i] as u16 + neighbors + 5) / 10) as u8;
        }
    }
    std::mem::swap(layer, scratch);
}

/// CSS mask-image: linear-gradient(black 72%, transparent 100%).
fn mask_bottom(layer: &mut Pixmap) {
    let h = layer.height() as f32;
    let stride = layer.width() as usize * 4;
    for (y, row) in layer.data_mut().chunks_exact_mut(stride).enumerate() {
        let fade = ((1.0 - (y as f32 + 0.5) / h) / 0.28).clamp(0.0, 1.0);
        if fade < 1.0 {
            let weight = (fade * 65536.0).round() as u32;
            for channel in row {
                *channel = ((*channel as u32 * weight + 32768) >> 16) as u8;
            }
        }
    }
}

fn midpoint(a: (f32, f32), b: (f32, f32)) -> (f32, f32) {
    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)
}

/// UI-side handle. The renderer and all resize/raster/blur work live off
/// the event loop. There is at most one frame in flight, not an animation
/// backlog; a slow renderer can never delay navigation or mouse input.
#[derive(Default)]
struct FrameQuality {
    tier: usize,
    slow: u16,
    fast: u16,
    average_ms: Option<f32>,
}

impl FrameQuality {
    fn scale(&self) -> f32 { [1.0, 0.85, 0.72, 0.62][self.tier] }

    fn observe(&mut self, ms: f32) {
        let average = self.average_ms.map_or(ms, |previous| previous * 0.85 + ms * 0.15);
        self.average_ms = Some(average);
        if average > 15.0 {
            self.slow = self.slow.saturating_add(1);
            self.fast = 0;
            if self.slow >= 24 && self.tier < 3 {
                self.tier += 1;
                self.slow = 0;
            }
        } else if average < 8.0 {
            self.fast = self.fast.saturating_add(1);
            self.slow = 0;
            if self.fast >= 180 && self.tier > 0 {
                self.tier -= 1;
                self.fast = 0;
            }
        } else {
            self.slow = self.slow.saturating_sub(1);
            self.fast = 0;
        }
    }
}

pub struct VibeView {
    request: std::sync::mpsc::SyncSender<FrameRequest>,
    frames: std::sync::mpsc::Receiver<FrameResult>,
    generation: u64,
    visible: bool,
    in_flight: bool,
    dimensions: (f32, f32, f32, f32),
    mode: VibeRenderMode,
    palette: Option<[Rgb; 3]>,
    pulse: u64,
}

struct FrameRequest {
    density: f32,
    generation: u64,
    bleed: f32,
    width: f32, height: f32, playing: bool, playback_active: bool, levels: Option<(f32, f32)>,
    mood: crate::vibe_taste::Mood,
    palette: Option<[Rgb; 3]>, pulse: u64, mode: VibeRenderMode,
}
enum SoftUpdate {
    Keep,
    Clear,
    Replace(SharedPixelBuffer<Rgba8Pixel>),
}

struct FramePixels {
    silk: SharedPixelBuffer<Rgba8Pixel>,
    soft: SoftUpdate,
    bounds: [f32; 4],
}

pub struct VibeFrame {
    pub silk: Image,
    /// None means reuse the previous soft texture; Some(default) clears it.
    pub soft: Option<Image>,
    pub bounds: [f32; 4],
    pub phase: f32,
}

struct FrameResult {
    generation: u64,
    image: Option<(FramePixels, f32)>,
}
impl VibeView {
    pub fn new(_window: slint::Weak<crate::MainWindow>) -> Self {
        use std::{sync::mpsc, time::Instant};
        let (request, work) = mpsc::sync_channel::<FrameRequest>(1);
        let (out, frames) = mpsc::sync_channel(1);
        std::thread::Builder::new().name("oryva-vibe-render".into()).spawn(move || {
            let mut renderer = VibeRenderer::unallocated();
            #[cfg(target_os = "linux")]
            if std::process::Command::new("gsettings")
                .args(["get", "org.gnome.desktop.interface", "enable-animations"])
                .output().is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"false")
            {
                renderer.motion = 0.3;
                let _ = _window.upgrade_in_event_loop(|ui| {
                    use slint::ComponentHandle;
                    ui.global::<crate::App>().set_reduced_motion(true);
                });
            }
            let mut quality = FrameQuality::default();
            let mut last: Option<(u64, Instant)> = None;
            let mut pulse = 0;
            let timing = std::env::var("ORYVA_UI_VIBE_TIMING").is_ok();
            loop {
                let req = match work.recv_timeout(std::time::Duration::from_secs(1)) {
                    Ok(req) => req,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        // Keep the last displayed texture and animation state, but
                        // release the worker's masks, angle tables and soft layers
                        // after sustained inactivity. Block until actually needed.
                        renderer.resize(1.0, 1.0);
                        let Ok(req) = work.recv() else { break };
                        req
                    }
                };
                let started = Instant::now();
                let resumed = last.is_none_or(|(generation, _)| generation != req.generation);
                let dt = last.filter(|(generation, _)| *generation == req.generation)
                    .map_or(0.016, |(_, at)| started.duration_since(at).as_secs_f32());
                last = Some((req.generation, started));
                renderer.playback_active = req.playback_active;
                renderer.set_mode(req.mode);
                renderer.set_mood(req.mood);
                if let Some(palette) = req.palette {
                    renderer.target_palette = palette;
                    renderer.has_track = true;
                } else { renderer.has_track = false; }
                if resumed { renderer.pulse = 0.0; renderer.glow_age = 0; }
                if pulse != req.pulse { pulse = req.pulse; renderer.trigger_like(); }
                let adaptive = matches!(req.mode, VibeRenderMode::Retimed | VibeRenderMode::Layered);
                // Only downsample the blurred layers; keep the fine strands sharp.
                let scale = if !adaptive { 1.0 } else if req.playback_active {
                    quality.scale().min(0.85)
                } else {
                    quality.scale().min(0.72)
                };
                let resized = renderer.resize_stage(req.width, req.height, scale, req.bleed, req.density);
                let updated = renderer.tick(dt, req.playing, req.levels);
                let image = (updated || resized || resumed).then(|| (renderer.render_live(resized || resumed), renderer.phase()));
                if image.is_some() && !resized && adaptive {
                    quality.observe(started.elapsed().as_secs_f32() * 1000.0);
                }
                if timing {
                    if let Some((frame, _)) = &image {
                        let bytes = frame.silk.as_bytes().len() + match &frame.soft {
                            SoftUpdate::Replace(pixels) => pixels.as_bytes().len(),
                            _ => 0,
                        };
                        println!("VIBE_FRAME render_us={} scale={scale:.2} mode={} texture_bytes={bytes}", started.elapsed().as_micros(), req.mode.label());
                    }
                }
                if out.send(FrameResult { generation: req.generation, image }).is_err() { break; }
            }
        }).expect("start Vibe renderer");
        Self { request, frames, generation: 0, visible: false, in_flight: false, dimensions: (0.0, 0.0, 0.0, 0.0),
            mode: VibeRenderMode::from_env(), palette: None, pulse: 0 }
    }
    pub fn set_visible(&mut self, visible: bool) {
        if self.visible != visible {
            self.visible = visible;
            self.generation = self.generation.wrapping_add(1);
        }
    }
    pub fn reset(&mut self) {
        self.palette = None;
        self.generation = self.generation.wrapping_add(1);
    }
    pub fn trigger_like(&mut self) { self.pulse = self.pulse.wrapping_add(1); }
    pub fn palette_from_cover(&mut self, rgba: &[u8], width: u32, height: u32) {
        self.palette = Some(palette_from_pixels(rgba, width, height));
    }
    pub fn mode(&self) -> VibeRenderMode { self.mode }
    pub fn cycle(&mut self) -> VibeRenderMode {
        self.mode = match self.mode {
            VibeRenderMode::Native => VibeRenderMode::Retimed,
            VibeRenderMode::Retimed => VibeRenderMode::Layered,
            VibeRenderMode::Layered => VibeRenderMode::Procedural,
            VibeRenderMode::Procedural => VibeRenderMode::Native,
        };
        self.generation = self.generation.wrapping_add(1);
        self.mode
    }
    pub fn frame(&mut self, stage: (f32, f32, f32, f32), playing: bool, playback_active: bool, levels: Option<(f32, f32)>, mood: crate::vibe_taste::Mood) -> Option<VibeFrame> {
        let (width, height, bleed, density) = stage;
        if self.dimensions != stage {
            self.dimensions = stage;
            self.generation = self.generation.wrapping_add(1);
        }
        let mut current = None;
        if let Ok(result) = self.frames.try_recv() {
            self.in_flight = false;
            if self.visible && result.generation == self.generation {
                current = result.image.map(|(pixels, phase)| VibeFrame {
                    silk: Image::from_rgba8_premultiplied(pixels.silk),
                    soft: match pixels.soft {
                        SoftUpdate::Keep => None,
                        SoftUpdate::Clear => Some(Image::default()),
                        SoftUpdate::Replace(pixels) => Some(Image::from_rgba8_premultiplied(pixels)),
                    },
                    bounds: pixels.bounds, phase,
                });
            }
        }
        if self.visible && !self.in_flight {
            let request = FrameRequest { generation: self.generation, width, height, bleed, density, playing,
                playback_active, levels, mood, palette: self.palette, pulse: self.pulse, mode: self.mode };
            if self.request.try_send(request).is_ok() { self.in_flight = true; }
        }
        current
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_silence_never_triggers_fallback_and_level_is_independent_of_bass() {
        let mut renderer = VibeRenderer::new();
        renderer.playing = true;
        for _ in 0..60 { renderer.step(0.016, Some((0.0, 0.0))); }
        assert_eq!(renderer.bass, 0.0);
        assert_eq!(renderer.level, 0.0);
        renderer.step(0.016, Some((0.0, 0.5)));
        assert!(renderer.level > 0.0);
        assert_eq!(renderer.bass, 0.0);
        renderer.step(0.016, Some((0.9, 0.5)));
        let hit = renderer.bass;
        renderer.step(0.016, Some((0.0, 0.0)));
        assert!(hit > 0.25 && renderer.bass > hit * 0.9 && renderer.bass < hit);
    }

    #[test]
    fn native_frames_follow_twenty_fps_cadence() {
        let mut renderer = VibeRenderer::new();
        renderer.set_mode(VibeRenderMode::Native);
        assert!(!renderer.tick(0.016, false, None));
        assert!(!renderer.tick(0.016, false, None));
        assert!(!renderer.tick(0.016, false, None));
        assert!(renderer.tick(0.016, false, None));
        assert!(!renderer.tick(0.016, false, None));
    }

    #[test]
    fn retimed_renderer_does_not_double_count_frame_remainder() {
        let mut renderer = VibeRenderer::new();
        renderer.set_mode(VibeRenderMode::Retimed);
        let initial_phase = renderer.phase();
        for _ in 0..100 { renderer.tick(0.016, false, None); }
        let elapsed = renderer.phase() - initial_phase;
        assert!((1.58..=1.601).contains(&elapsed), "elapsed phase {elapsed}");
    }

    #[test]
    fn fast_soft_composite_preserves_reference_frame() {
        let mut reference = VibeRenderer::new();
        reference.set_mode(VibeRenderMode::Native);
        reference.resize(480.0, 350.0);
        let mut fast = VibeRenderer::new();
        fast.set_mode(VibeRenderMode::Retimed);
        fast.resize(480.0, 350.0);
        for pulse in [0.0, 0.8] {
            reference.pulse = pulse;
            fast.pulse = pulse;
            reference.glow_age = 0;
            fast.glow_age = 0;
            reference.draw();
            fast.draw();
            let errors = reference.pixmap.data().iter().zip(fast.pixmap.data())
                .map(|(a,b)| a.abs_diff(*b) as u64);
            let sum = errors.sum::<u64>();
            let mean = sum as f64 / fast.pixmap.data().len() as f64;
            assert!(mean < 3.0, "mean channel error {mean}");
            assert!(fast.pixmap.data().chunks_exact(4).all(|p| p[..3].iter().all(|c| *c <= p[3])));
        }
    }

    #[test]
    fn silk_crop_matches_exact_edges_across_cache_lines() {
        for width in [15, 16, 17, 47, 64, 129] {
            let mut pixmap = Pixmap::new(width, 3).unwrap();
            for x in 0..width {
                let offset = ((width + x) * 4) as usize;
                pixmap.data_mut()[offset + 3] = 1;
                let (pixels, bounds) = crop_silk(&pixmap);
                let start = x.saturating_sub(1);
                let end = (x + 2).min(width);
                assert_eq!(bounds, [start as f32 / width as f32, 0., (end - start) as f32 / width as f32, 1.]);
                assert_eq!(pixels.as_bytes()[((end - start + x - start) * 4 + 3) as usize], 1);
                pixmap.data_mut()[offset + 3] = 0;
            }
        }
    }

    #[test]
    fn cropped_silk_retains_every_painted_pixel_and_filter_border() {
        let mut pixmap = Pixmap::new(12, 8).unwrap();
        for (x, y) in [(3, 2), (7, 2), (5, 4)] {
            let offset = (y * 12 + x) * 4;
            pixmap.data_mut()[offset..offset + 4].copy_from_slice(&[50, 80, 90, 100]);
        }
        let (pixels, bounds) = crop_silk(&pixmap);
        assert_eq!((pixels.width(), pixels.height()), (7, 5));
        assert_eq!(bounds, [2.0 / 12.0, 1.0 / 8.0, 7.0 / 12.0, 5.0 / 8.0]);
        for (y, row) in pixels.as_bytes().chunks_exact(7 * 4).enumerate() {
            let start = ((y + 1) * 12 + 2) * 4;
            assert_eq!(row, &pixmap.data()[start..start + 7 * 4]);
        }
        pixmap.fill(Color::TRANSPARENT);
        let (empty, bounds) = crop_silk(&pixmap);
        assert_eq!(bounds, [0.0; 4]);
        assert_eq!(empty.as_bytes(), &[0u8; 4]);
    }

    #[test]
    fn layered_frames_preserve_composite_and_reuse_soft_texture() {
        let mut reference = VibeRenderer::new();
        reference.set_mode(VibeRenderMode::Retimed);
        reference.resize(1200.0, 470.0);
        let mut layered = VibeRenderer::new();
        layered.set_mode(VibeRenderMode::Layered);
        layered.resize(1200.0, 470.0);
        let mut last_soft: Option<Pixmap> = None;
        for i in 0..6 {
            for renderer in [&mut reference, &mut layered] {
                renderer.time = i as f32 / 60.0;
                renderer.pulse = if i >= 2 { 0.8 } else { 0.0 };
            }
            reference.draw();
            let frame = layered.render_live(false);
            let mut uploaded = frame.silk.as_bytes().len();
            match frame.soft {
                SoftUpdate::Replace(pixels) => {
                    assert!(i % 2 == 0 || i >= 2);
                    uploaded += pixels.as_bytes().len();
                    let mut soft = Pixmap::new(pixels.width(), pixels.height()).unwrap();
                    soft.data_mut().copy_from_slice(pixels.as_bytes());
                    last_soft = Some(soft);
                }
                SoftUpdate::Keep => assert_eq!(i, 1),
                SoftUpdate::Clear => panic!("layered frame must not clear lighting"),
            }
            let mut reconstructed = Pixmap::new(layered.width, layered.height).unwrap();
            let x = (frame.bounds[0] * layered.width as f32).round() as usize;
            let y = (frame.bounds[1] * layered.height as f32).round() as usize;
            let stride = layered.width as usize * 4;
            let sw = frame.silk.width() as usize * 4;
            for (row, pixels) in frame.silk.as_bytes().chunks_exact(sw).enumerate() {
                let start = (y + row) * stride + x * 4;
                reconstructed.data_mut()[start..start+sw].copy_from_slice(pixels);
            }
            assert_eq!(reconstructed.data(), layered.pixmap.data(), "silk crop changed a pixel");
            bilinear_behind(&mut reconstructed, last_soft.as_ref().unwrap(),
                &layered.upscale_x, &layered.upscale_y);
            assert_eq!(reconstructed.data(), reference.pixmap.data(), "composite changed at frame {i}");
            assert!(uploaded < reference.pixmap.data().len(), "layered upload must be smaller");
        }
        // A visibility/account generation change may occur on a silk-only
        // frame. Republish soft pixels even if their raster was not refreshed.
        layered.render_live(false);
        assert!(matches!(layered.render_live(true).soft, SoftUpdate::Replace(_)));
        layered.resize_with_quality(916.0, 470.0, 0.72);
        assert!(matches!(layered.render_live(false).soft, SoftUpdate::Replace(_)));
        layered.set_mode(VibeRenderMode::Retimed);
        assert!(matches!(layered.render_live(true).soft, SoftUpdate::Clear));
    }

    #[test]
    fn strand_smoothing_preserves_thin_line_brightness_and_alpha() {
        let mut layer = Pixmap::new(5, 5).unwrap();
        let mut scratch = Pixmap::new(5, 5).unwrap();
        scratch.fill(Color::WHITE);
        for row in layer.data_mut().chunks_exact_mut(20) {
            row[8..12].copy_from_slice(&[50, 100, 150, 200]);
        }
        smooth_strands(&mut layer, &mut scratch);
        let row = &layer.data()[40..60];
        assert_eq!(&row[8..12], &[40, 80, 120, 160]);
        assert_eq!(&row[4..8], &[5, 10, 15, 20]);
        assert_eq!(&row[12..16], &row[4..8]);
        assert_eq!(&row[..4], &[0; 4]);
    }

    #[test]
    fn adaptive_quality_preserves_wave_strokes() {
        let mut renderer = VibeRenderer::new();
        renderer.set_mode(VibeRenderMode::Layered);
        renderer.resize_stage(627.0, 470.0, 1.0, 64.0, 1.0);
        let full = renderer.render_live(true);
        let glow_width = renderer.glow.width();
        renderer.resize_stage(627.0, 470.0, 0.62, 64.0, 1.0);
        let reduced = renderer.render_live(false);
        assert!(renderer.glow.width() < glow_width);
        assert_eq!((renderer.width, renderer.height), (627, 470));
        assert_eq!(full.bounds, reduced.bounds);
        assert!(full.silk.as_bytes() == reduced.silk.as_bytes());
    }

    #[test]
    fn quality_changes_only_after_sustained_load_and_recovers_slowly() {
        let mut quality = FrameQuality::default();
        for _ in 0..23 { quality.observe(25.0); }
        assert_eq!(quality.scale(), 1.0);
        quality.observe(25.0);
        assert_eq!(quality.scale(), 0.85);
        for _ in 0..179 { quality.observe(5.0); }
        assert_eq!(quality.scale(), 0.85);
        for _ in 0..30 { quality.observe(5.0); }
        assert_eq!(quality.scale(), 1.0);
    }

    #[test]
    fn banded_strokes_cover_the_full_raster_even_at_clipped_edges() {
        for (cx, cy, scale, width) in [(230., 192., 1., 1.4), (360., 90., 0.72, 3.2), (60., 80., 0.4, 57.)] {
            let mut target = Pixmap::new(460, 384).unwrap();
            let mut mask = target.clone();
            let angles = conic_angles(460, 384, scale, cx, cy);
            let path = VibeRenderer::strand_path(cx, cy, 180., 4.02, 1.2);
            VibeRenderer::stroke_lit(&mut target, &mut mask, &angles, &path, width,
                4.02, WHITE, WHITE, 1., 1., Transform::from_scale(scale, scale));
            for (raw, lit) in mask.pixels().iter().zip(target.pixels()) {
                // The darkest conic stop is 0.12. Any coverage >= 5
                // must therefore contribute at least one alpha unit.
                assert!(raw.alpha() < 5 || lit.alpha() > 0);
            }
        }
    }

    #[test]
    fn dirty_scratch_does_not_change_stroke_output() {
        let mut clean = Pixmap::new(120, 120).unwrap();
        let mut dirty = clean.clone();
        let mut mask = clean.clone();
        let mut old_mask = clean.clone();
        old_mask.fill(Color::WHITE);
        let angles = conic_angles(120, 120, 1.0, 60.0, 60.0);
        let points = VibeRenderer::strand_path(60.0, 60.0, 25.0, 0.0, 0.0);
        for (target, scratch) in [(&mut clean, &mut mask), (&mut dirty, &mut old_mask)] {
            VibeRenderer::stroke_lit(target, scratch, &angles, &points, 12.0,
                0.0, WHITE, WHITE, 1.0, 0.5, Transform::identity());
        }
        assert_eq!(clean.data(), dirty.data());
    }

    #[test]
    fn conic_closed_stroke_never_accumulates_at_arc_joins() {
        let mut target = Pixmap::new(100, 100).unwrap();
        let mut mask = target.clone();
        let points = VibeRenderer::strand_path(50.0, 50.0, 25.0, 0.0, 0.0);
        let angles = conic_angles(100, 100, 1.0, 50.0, 50.0);
        VibeRenderer::stroke_lit(&mut target, &mut mask, &angles, &points, 12.0,
            0.0, WHITE, WHITE, 1.0, 0.5, Transform::identity());
        let max_alpha = target.data().chunks_exact(4).map(|p| p[3]).max().unwrap();
        assert!(max_alpha > 100 && max_alpha <= 128, "a stroke must not add itself: {max_alpha}");
        assert!(target.data().chunks_exact(4).all(|p| p[..3].iter().all(|c| *c <= p[3])));
    }

    #[test]
    fn phone_density_sharpens_only_the_strands() {
        let mut renderer = VibeRenderer::new();
        renderer.resize(390., 470.);
        let glow = (renderer.glow.width(), renderer.glow.height());
        assert!(renderer.resize_stage(390., 470., 1., 0., 2.5));
        assert_eq!((renderer.width, renderer.height), (975, 1175));
        assert_eq!((renderer.glow.width(), renderer.glow.height()), glow);
        assert!(!renderer.resize_stage(390., 470., 1., 0., 2.5));
        renderer.draw();
        assert!(renderer.pixmap.data().chunks_exact(4).any(|p| p[3] > 0));
    }

    #[test]
    fn normal_hero_retains_silk_resolution_with_bounded_stage() {
        let mut renderer = VibeRenderer::new();
        renderer.resize(1200.0, 470.0);
        assert_eq!((renderer.width, renderer.height), (1200, 470));
        assert_eq!(renderer.silk_angles.len(), 1200 * 470);
        assert!(renderer.silk_angles.iter().all(|&angle| usize::from(angle) < COLOR_SEGMENTS * 256));
        renderer.resize(1920.0, 1100.0);
        assert_eq!((renderer.width, renderer.height), (1920, 1100));
        renderer.resize(3840.0, 2160.0);
        assert_eq!((renderer.width, renderer.height), (1920, 1080));
    }

    #[test]
    fn native_bloom_contains_visible_strands() {
        let mut renderer = VibeRenderer::new();
        renderer.set_mode(VibeRenderMode::Native);
        renderer.resize(320.0, 240.0);
        renderer.draw();
        assert!(renderer.bloom.data().chunks_exact(4).any(|pixel| pixel[3] > 0));
    }
}
