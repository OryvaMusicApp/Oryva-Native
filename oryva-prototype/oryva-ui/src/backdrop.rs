//! Desktop Kawarp. The cover is tinted and Kawase-blurred once per change.
//! The animated field is low frequency: sample it on a small grid and let
//! Slint's linear image filter do the final upscale on every renderer.
use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    time::Instant,
};

pub const SIZE: usize = 160;
type Cover = SharedPixelBuffer<Rgba8Pixel>;
type Frame = SharedPixelBuffer<Rgb8Pixel>;
type Color = [f32; 3];
type Job = (usize, Option<Cover>, i32, f32);

// Keep the final dither at screen resolution instead of enlarging it
// with the low-frequency warp. Reuse one tile across frames and tracks.
pub fn grain() -> Image {
    let mut tile = Cover::new(128, 128);
    let mut seed = 0x7c31_a245_u32;
    for pixel in tile.make_mut_slice() {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let white = seed & 1 == 1;
        let value = if white { 255 } else { 0 };
        let alpha = (seed >> 30) as u8 * if white { 1 } else { 2 };
        *pixel = Rgba8Pixel { r: value, g: value, b: value, a: alpha };
    }
    Image::from_rgba8(tile)
}

pub struct Renderer {
    send: SyncSender<Job>,
    output: Receiver<(usize, Frame)>,
    pending: bool,
    pub cover: Option<usize>,
}

impl Renderer {
    pub fn start() -> Option<Self> {
        let (send, input) = mpsc::sync_channel::<Job>(1);
        let (done, output) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("oryva-backdrop".into())
            .spawn(move || {
                let mut scene = Scene::default();
                let mut last = Instant::now();
                while let Ok((id, cover, quality, progress)) = input.recv() {
                    let now = Instant::now();
                    let dt = (now - last).as_secs_f32().min(0.1);
                    last = now;
                    if let Some(cover) = cover {
                        scene.replace(prepare(&cover));
                    }
                    if done.send((id, scene.render(dt, quality, progress))).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            send,
            output,
            pending: false,
            cover: None,
        })
    }

    // At most one frame in flight, even when the UI or the worker stalls.
    pub fn tick(&mut self, id: usize, pixels: Option<Cover>, quality: i32, progress: f32) -> Option<Image> {
        let result = self.output.try_recv().ok().and_then(|(ready, frame)| {
            self.pending = false;
            (ready == id).then(|| Image::from_rgb8(frame))
        });
        if !self.pending
            && (self.cover == Some(id) || pixels.is_some())
            && self.send.try_send((id, pixels, quality, progress)).is_ok()
        {
            self.pending = true;
            self.cover = Some(id);
        }
        result
    }
}

fn mix(a: Color, b: Color, amount: f32) -> Color {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * amount)
}

fn luma(c: Color) -> f32 {
    0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2]
}

fn sample(src: &[Color], x: f32, y: f32) -> Color {
    let x = x.clamp(0., (SIZE - 1) as f32);
    let y = y.clamp(0., (SIZE - 1) as f32);
    let left = x as usize;
    let right = (left + 1).min(SIZE - 1);
    let row = |j| mix(src[j * SIZE + left], src[j * SIZE + right], x.fract());
    mix(
        row(y as usize),
        row((y as usize + 1).min(SIZE - 1)),
        y.fract(),
    )
}

fn prepare(cover: &Cover) -> Vec<Color> {
    let mut src: Vec<_> = cover
        .as_slice()
        .iter()
        .map(|p| {
            let color = [p.r as f32, p.g as f32, p.b as f32];
            let l = (luma(color) / 127.5).min(1.);
            mix(color, [40., 40., 60.], (1. - l * l * (3. - 2. * l)) * 0.15)
        })
        .collect();
    let mut dst = src.clone();
    for d in [0.5, 1.5, 2.5, 3.5] {
        for (i, pixel) in dst.iter_mut().enumerate() {
            let x = (i % SIZE) as f32;
            let y = (i / SIZE) as f32;
            let pair = |y| mix(sample(&src, x - d, y), sample(&src, x + d, y), 0.5);
            *pixel = mix(pair(y - d), pair(y + d), 0.5);
        }
        std::mem::swap(&mut src, &mut dst);
    }
    src
}

// Same skewed triangular lattice and gradient permutation as the WebGL
// domain-warp shader. Integer modulo avoids precision loss at negative UVs.
fn noise(x: f32, y: f32) -> f32 {
    let skew = (x + y) * 0.3660254;
    let i = (x + skew).floor() as i32;
    let j = (y + skew).floor() as i32;
    let unskew = (i + j) as f32 * 0.21132487;
    let x = x - i as f32 + unskew;
    let y = y - j as f32 + unskew;
    let permute = |n: i32| ((34 * n + 1) * n).rem_euclid(289);
    let corner = |dx: i32, dy: i32| {
        let s = (dx + dy) as f32 * 0.21132487;
        let u = x - dx as f32 + s;
        let v = y - dy as f32 + s;
        let m = (0.5 - u * u - v * v).max(0.);
        let p = permute(permute((j + dy).rem_euclid(289)) + (i + dx).rem_euclid(289));
        let a = 2. * (p % 41) as f32 / 41. - 1.;
        let h = a.abs() - 0.5;
        let g = a - (a + 0.5).floor();
        m * m * m * m * (1.7928429 - 0.85373473 * (g * g + h * h)) * (g * u + h * v)
    };
    let half = i32::from(x > y);
    130. * (corner(0, 0) + corner(half, 1 - half) + corner(1, 1))
}

#[derive(Default)]
struct Scene {
    previous: Vec<Color>,
    current: Vec<Color>,
    blend: f32,
    weight: f32,
    time: f32,
}

impl Scene {
    fn replace(&mut self, next: Vec<Color>) {
        // Interrupt a transition at the currently visible color, not its target.
        for (a, b) in self.current.iter_mut().zip(&self.previous) {
            *a = mix(*b, *a, self.weight);
        }
        self.previous = std::mem::replace(&mut self.current, next);
        self.blend = if self.previous.is_empty() { 1. } else { 0. };
        self.weight = self.blend;
    }

    fn render(&mut self, dt: f32, quality: i32, progress: f32) -> Frame {
        let (warp, speed, saturation, w, h) = match quality {
            1 => (0.84, 0.76, 1.2, 128, 80),
            2 => (0.55, 0.52, 1.08, 96, 60),
            _ => (1.1, 1., 1.3, 192, 120),
        };
        self.time += dt * speed;
        self.weight = if progress < 1. && !self.previous.is_empty() {
            // Follow the cover transition instead of the ordinary one-second fade.
            self.blend = 1.;
            progress
        } else {
            self.blend = (self.blend + dt).min(1.);
            0.5 - 0.5 * (self.blend * std::f32::consts::PI).cos()
        };
        if self.weight == 1. {
            self.previous.clear();
        }
        let t = self.time * 0.08;
        let mut frame = Frame::new(w, h);
        for (i, pixel) in frame.make_mut_slice().iter_mut().enumerate() {
            let x = ((i % w as usize) as f32 + 0.5) / w as f32 - 0.5;
            // WebGL uploads the cover with UNPACK_FLIP_Y_WEBGL disabled.
            let y = 0.5 - ((i / w as usize) as f32 + 0.5) / h as f32;
            let u = x / 1.18 + 0.5;
            let v = y / 1.18 + 0.5;
            let qx = noise(u * 0.5 + t * 0.6, v * 0.5 + t * 0.4);
            let qy = noise(u * 0.5 - t * 0.5 + 43.12, v * 0.5 + t * 0.7 + 17.89);
            let a = u * 1.1 + qx * 0.7;
            let b = v * 1.1 + qy * 0.7;
            let rx = noise(a + t * 0.9, b - t * 0.7);
            let ry = noise(a - t * 0.6 + 92.41, b + t + 61.27);
            let coord = |uv: f32, q: f32, r: f32| {
                (uv + (0.6 * q + 0.4 * r) * warp * 0.28) * SIZE as f32 - 0.5
            };
            let sx = coord(u, qx, rx);
            let sy = coord(v, qy, ry);
            let mut color = sample(&self.current, sx, sy);
            if self.weight < 1. {
                color = mix(sample(&self.previous, sx, sy), color, self.weight);
            }
            let vignette = 1. - (x * x + y * y) * 0.3;
            let rgb = mix([luma(color); 3], color, saturation);
            let [r, g, b] = rgb.map(|c| (c * vignette).round() as u8);
            *pixel = Rgb8Pixel { r, g, b };
        }
        frame
    }
}

#[test]
fn interrupted_transition_starts_at_the_visible_eased_color() {
    let mut scene = Scene::default();
    scene.replace(vec![[0.; 3]; SIZE * SIZE]);
    scene.replace(vec![[200.; 3]; SIZE * SIZE]);
    scene.render(0.25, 2, 1.);
    scene.replace(vec![[100.; 3]; SIZE * SIZE]);
    assert!((scene.previous[0][0] - 29.28932).abs() < 0.001);
    assert_eq!(scene.weight, 0.);
    scene.render(1., 2, 0.5);
    assert_eq!(scene.weight, 0.5);
    assert!(!scene.previous.is_empty());
    scene.render(1., 2, 1.);
    assert!(scene.previous.is_empty());
}
