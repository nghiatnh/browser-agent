//! Background screencast -> vision pipeline.
//!
//! Frames arrive from `Page.screencastFrame` at whatever rate Chrome produces
//! them. Every frame is:
//!   1. decoded and pushed to the `watch` channel (for instant error shots),
//!   2. throttled to at most one frame per `MIN_INTERVAL`,
//!   3. compared against the previous 32x32 grayscale thumbnail (pixel diff),
//!   4. downscaled and sent to the vision worker asynchronously (max 3 in flight).
//!
//! Results land in a `BTreeMap<seq, ..>` so the main loop can drain them in
//! capture order, never in completion order.

use crate::llm::LlmClient;
use anyhow::{Context, Result};
use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, GrayImage};
use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tracing::{debug, warn};

pub const MIN_INTERVAL: Duration = Duration::from_millis(400);
pub const DIFF_THRESHOLD: f32 = 0.03;
pub const MAX_INFLIGHT: usize = 3;
pub const MAX_VISION_WIDTH: u32 = 640;
pub const VISION_JPEG_QUALITY: u8 = 55;

pub const VISION_PROMPT: &str = "You are the eyes of a browser automation agent. \
Describe the CURRENT UI state in at most 2 short English sentences. \
Focus on: what the page is showing, any modal/dialog/cookie banner, error message or toast, \
loading spinner, captcha/login wall, and whether the main content looks empty or broken. \
No preamble, no markdown, no element numbering.";

#[derive(Debug, Clone)]
struct Entry {
    submitted_at: Instant,
    text: String,
}

struct Inner {
    client: LlmClient,
    seq: AtomicU64,
    inflight: AtomicUsize,
    permits: Arc<Semaphore>,
    results: Mutex<BTreeMap<u64, Entry>>,
    last_submit: Mutex<Option<Instant>>,
    thumb: Mutex<Option<Vec<u8>>>,
    drained_at: Mutex<Option<Instant>>,
    enabled: bool,
}

#[derive(Clone)]
pub struct VisionPipeline {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for VisionPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VisionPipeline")
            .field("inflight", &self.inflight())
            .finish()
    }
}

impl VisionPipeline {
    pub fn new(client: LlmClient, enabled: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                client,
                seq: AtomicU64::new(1),
                inflight: AtomicUsize::new(0),
                permits: Arc::new(Semaphore::new(MAX_INFLIGHT)),
                results: Mutex::new(BTreeMap::new()),
                last_submit: Mutex::new(None),
                thumb: Mutex::new(None),
                drained_at: Mutex::new(None),
                enabled,
            }),
        }
    }

    pub fn inflight(&self) -> usize {
        self.inner.inflight.load(Ordering::SeqCst)
    }

    /// Called from the screencast task. Never blocks the CDP event loop.
    pub fn submit(self: &Arc<Self>, jpeg: Vec<u8>) {
        if !self.inner.enabled {
            return;
        }
        let now = Instant::now();
        {
            let mut last = self.inner.last_submit.lock().unwrap();
            if let Some(prev) = *last {
                if now.duration_since(prev) < MIN_INTERVAL {
                    return;
                }
            }
            *last = Some(now);
        }

        let seq = self.inner.seq.fetch_add(1, Ordering::SeqCst);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.process(seq, jpeg, now).await;
        });
    }

    async fn process(self: Arc<Self>, seq: u64, jpeg: Vec<u8>, submitted_at: Instant) {
        let thumb_slot = Arc::clone(&self.inner);
        let prepared = tokio::task::spawn_blocking(move || prepare_frame(&thumb_slot, &jpeg, seq))
            .await
            .ok()
            .flatten();
        let Some(image_b64) = prepared else {
            return;
        };

        let Ok(permit) = Arc::clone(&self.inner.permits).try_acquire_owned() else {
            debug!(seq, "vision: all slots busy, dropping frame");
            return;
        };

        self.inner.inflight.fetch_add(1, Ordering::SeqCst);
        let result = tokio::time::timeout(
            Duration::from_secs(25),
            self.inner.client.describe_image(&image_b64, VISION_PROMPT),
        )
        .await;

        match result {
            Ok(Ok(text)) => {
                let text = text.trim().replace('\n', " ");
                if !text.is_empty() {
                    debug!(seq, text = %text, "vision frame described");
                    self.inner
                        .results
                        .lock()
                        .unwrap()
                        .insert(seq, Entry { submitted_at, text });
                }
            }
            Ok(Err(err)) => warn!(seq, "vision request failed: {err:#}"),
            Err(_) => warn!(seq, "vision request timed out"),
        }

        self.inner.inflight.fetch_sub(1, Ordering::SeqCst);
        drop(permit);
    }

    /// Wait (briefly) for in-flight descriptions, then return them oldest first.
    ///
    /// Entries describing frames captured before the previous drain are dropped:
    /// they belong to a UI state the brain already reasoned about.
    pub async fn timeline(&self, wait_ms: u64) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while self.inflight() > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let now = Instant::now();
        let mut drained_at = self.inner.drained_at.lock().unwrap();
        let cutoff = *drained_at;
        *drained_at = Some(now);

        let mut results = self.inner.results.lock().unwrap();
        let entries = std::mem::take(&mut *results);
        entries
            .into_iter()
            .filter(|(_, entry)| cutoff.map(|c| entry.submitted_at >= c).unwrap_or(true))
            .map(|(_, entry)| entry.text)
            .collect()
    }
}

/// Throttle-independent part: decode, pixel-diff, downscale, base64.
fn prepare_frame(inner: &Arc<Inner>, jpeg: &[u8], seq: u64) -> Option<String> {
    let img = match image::load_from_memory(jpeg) {
        Ok(img) => img,
        Err(err) => {
            debug!(seq, "vision: undecodable frame: {err}");
            return None;
        }
    };

    let thumb = thumbnail(&img);
    {
        let mut slot = inner.thumb.lock().unwrap();
        if let Some(prev) = slot.as_ref() {
            let ratio = diff_ratio(prev, &thumb);
            if ratio < DIFF_THRESHOLD {
                debug!(seq, ratio, "vision: frame skipped (no meaningful change)");
                return None;
            }
        }
        *slot = Some(thumb);
    }

    match downscale_jpeg(&img, MAX_VISION_WIDTH, VISION_JPEG_QUALITY) {
        Ok(bytes) => Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        Err(err) => {
            debug!(seq, "vision: downscale failed: {err}");
            None
        }
    }
}

pub fn thumbnail(img: &DynamicImage) -> Vec<u8> {
    let gray: GrayImage = img.to_luma8();
    image::imageops::resize(&gray, 32, 32, image::imageops::FilterType::Triangle)
        .into_raw()
}

/// Normalised mean absolute difference in `0.0..=1.0`.
pub fn diff_ratio(a: &[u8], b: &[u8]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 1.0;
    }
    let sum: u64 = a
        .iter()
        .zip(b.iter())
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
        .sum();
    (sum as f32) / (a.len() as f32 * 255.0)
}

pub fn downscale_jpeg(img: &DynamicImage, max_width: u32, quality: u8) -> Result<Vec<u8>> {
    let (w, h) = (img.width(), img.height());
    let resized = if w > max_width {
        let nh = ((h as f32) * (max_width as f32 / w as f32)).round().max(1.0) as u32;
        img.resize_exact(max_width, nh, image::imageops::FilterType::Triangle)
    } else {
        img.clone()
    };

    let mut buf: Vec<u8> = Vec::new();
    let mut cursor = Cursor::new(&mut buf);
    JpegEncoder::new_with_quality(&mut cursor, quality)
        .encode_image(&resized)
        .context("encoding downscaled jpeg")?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    fn rgb_jpeg(w: u32, h: u32, color: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, Rgb(color));
        let mut buf = Vec::new();
        let mut cursor = Cursor::new(&mut buf);
        JpegEncoder::new_with_quality(&mut cursor, 80)
            .encode_image(&DynamicImage::ImageRgb8(img))
            .unwrap();
        buf
    }

    #[test]
    fn identical_frames_have_zero_diff() {
        let a = vec![10u8; 32 * 32];
        assert_eq!(diff_ratio(&a, &a), 0.0);
    }

    #[test]
    fn different_frames_exceed_threshold() {
        let a = vec![0u8; 32 * 32];
        let b = vec![120u8; 32 * 32];
        assert!(diff_ratio(&a, &b) > DIFF_THRESHOLD);
    }

    #[test]
    fn downscale_caps_width_and_keeps_aspect() {
        let img = image::load_from_memory(&rgb_jpeg(1280, 800, [200, 10, 10])).unwrap();
        let small = image::load_from_memory(&downscale_jpeg(&img, 640, 55).unwrap()).unwrap();
        assert_eq!(small.width(), 640);
        assert_eq!(small.height(), 400);
    }

    #[test]
    fn thumbnail_is_32x32_grayscale() {
        let img = image::load_from_memory(&rgb_jpeg(500, 300, [0, 200, 0])).unwrap();
        assert_eq!(thumbnail(&img).len(), 32 * 32);
    }
}
