//! The `look` action: screenshot on tmpfs -> eyes model -> text. The image
//! never enters the conversation history.

use anyhow::{bail, Result};
use base64::Engine;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Config;
use crate::llm::LlmClient;

/// The model that looks at screenshots; a trait so tests need no HTTP.
#[async_trait::async_trait]
pub trait VisionModel: Send + Sync {
    async fn describe(&self, jpeg_b64: &str, prompt: &str) -> Result<String>;
}

#[async_trait::async_trait]
impl VisionModel for LlmClient {
    async fn describe(&self, jpeg_b64: &str, prompt: &str) -> Result<String> {
        self.chat_vision(jpeg_b64, prompt, 200).await
    }
}

/// Screenshots live on tmpfs when the machine has one, so `look` never waits on
/// a real disk write.
pub fn screenshot_path(step: usize) -> PathBuf {
    PathBuf::from("/dev/shm/browser-agent").join(format!("look-{step}.jpg"))
}

const LIMIT: u8 = 6;
const MAX_ANSWER_CHARS: usize = 600;

pub struct Eyes {
    model: Arc<dyn VisionModel>,
    dir: PathBuf,
    used: u8,
    limit: u8,
    disabled: bool,
}

impl Eyes {
    /// `None` when the run disabled `look`; a broken eyes endpoint only turns
    /// `look` off, it does not fail the run.
    pub fn new(cfg: &Config) -> Option<Self> {
        if !cfg.look_enabled {
            return None;
        }
        let model = match LlmClient::new(cfg.eyes.clone()) {
            Ok(client) => Arc::new(client) as Arc<dyn VisionModel>,
            Err(err) => {
                tracing::warn!(error = %format!("{err:#}"), "look disabled: the eyes client cannot be built");
                return None;
            }
        };
        Some(Self::with_model(model, screenshot_dir(cfg)))
    }

    pub fn with_model(model: Arc<dyn VisionModel>, dir: PathBuf) -> Self {
        Self {
            model,
            dir,
            used: 0,
            limit: LIMIT,
            disabled: false,
        }
    }

    pub fn available(&self) -> bool {
        !self.disabled && self.used < self.limit
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path_for(&self, step: usize) -> PathBuf {
        self.dir.join(format!("look-{step}.jpg"))
    }

    /// One screenshot, one question, text back. A failure disables `look` for
    /// the rest of the run: if the model rejects one image it will reject the
    /// next, and the task must still finish on the DOM alone.
    pub async fn look(&mut self, jpeg: &[u8], question: &str) -> Result<String> {
        if !self.available() {
            bail!("look is off for the rest of this run (budget used or the eyes model failed)");
        }
        self.used += 1;
        let encoded = base64::engine::general_purpose::STANDARD.encode(jpeg);
        match self.model.describe(&encoded, question).await {
            Ok(text) => Ok(truncate(text.trim(), MAX_ANSWER_CHARS)),
            Err(err) => {
                self.disabled = true;
                Err(err.context("the eyes model failed; look is off for the rest of the run"))
            }
        }
    }
}

fn screenshot_dir(cfg: &Config) -> PathBuf {
    if Path::new("/dev/shm").is_dir() {
        screenshot_path(0)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cfg.screenshot_dir.clone())
    } else {
        cfg.screenshot_dir.clone()
    }
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((idx, _)) => format!("{}…", &text[..idx]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Scripted eyes: each `describe` pops the next result.
    struct FakeEyes {
        results: Mutex<Vec<Result<String>>>,
        seen: Mutex<Vec<String>>,
    }

    impl FakeEyes {
        fn new(results: Vec<Result<String>>) -> Arc<Self> {
            Arc::new(Self {
                results: Mutex::new(results),
                seen: Mutex::new(Vec::new()),
            })
        }

        fn prompts(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl VisionModel for FakeEyes {
        async fn describe(&self, jpeg_b64: &str, prompt: &str) -> Result<String> {
            self.seen
                .lock()
                .unwrap()
                .push(format!("{prompt}|{jpeg_b64}"));
            self.results
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Ok("ok".to_string()))
        }
    }

    fn eyes(results: Vec<Result<String>>) -> (Eyes, Arc<FakeEyes>) {
        let fake = FakeEyes::new(results.into_iter().rev().collect());
        (
            Eyes::with_model(fake.clone(), PathBuf::from("/dev/shm/browser-agent")),
            fake,
        )
    }

    #[tokio::test]
    async fn the_image_is_sent_as_base64_and_the_answer_is_returned() {
        let (mut eyes, fake) = eyes(vec![Ok("a blue button".to_string())]);
        let answer = eyes
            .look(b"\xFF\xD8\xFFjpeg", "what colour is the button?")
            .await
            .unwrap();
        assert_eq!(answer, "a blue button");
        let seen = fake.prompts();
        assert_eq!(seen.len(), 1);
        let (prompt, encoded) = seen[0].split_once('|').unwrap();
        assert_eq!(prompt, "what colour is the button?");
        assert!(
            encoded.starts_with("/9j/"),
            "the image must arrive as base64: {encoded}"
        );
    }

    #[tokio::test]
    async fn look_disables_itself_after_the_model_rejects_the_image() {
        let (mut eyes, _fake) = eyes(vec![Err(anyhow::anyhow!("model does not support images"))]);
        let err = eyes
            .look(b"\xFF\xD8\xFF", "what is this?")
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("does not support images"),
            "{err:#}"
        );
        assert!(
            !eyes.available(),
            "look must be switched off for the rest of the run"
        );
    }

    #[tokio::test]
    async fn look_stops_after_six_calls() {
        let (mut eyes, _fake) = eyes(vec![Ok("ok".to_string())]);
        for _ in 0..6 {
            eyes.look(b"\xFF\xD8\xFF", "q").await.unwrap();
        }
        assert!(!eyes.available());
        let err = eyes.look(b"\xFF\xD8\xFF", "q").await.unwrap_err();
        assert!(format!("{err:#}").contains("look is off"), "{err:#}");
    }

    #[tokio::test]
    async fn a_long_answer_is_cut_to_a_budget() {
        let (mut eyes, _fake) = eyes(vec![Ok("x".repeat(2000))]);
        let answer = eyes.look(b"\xFF\xD8\xFF", "q").await.unwrap();
        assert_eq!(
            answer.chars().count(),
            MAX_ANSWER_CHARS + 1,
            "600 chars plus the ellipsis"
        );
        assert!(answer.ends_with('…'));
    }

    #[test]
    fn screenshot_path_is_on_tmpfs() {
        assert!(screenshot_path(9).starts_with("/dev/shm/browser-agent/"));
        assert_eq!(
            screenshot_path(9).file_name().unwrap().to_string_lossy(),
            "look-9.jpg"
        );
    }
}
