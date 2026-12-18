use image::imageops::FilterType;
use image::DynamicImage;
use ndarray::{Array2, Array4};
use ort::environment::Environment;
use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::TensorRef;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use tokenizers::{EncodeOptions, Tokenizer};

pub const EMBEDDING_DIM: usize = 512;
pub const MODEL_NAME: &str = "mobileclip2-s0";
const VISION_SIZE: u32 = 256;
const TEXT_CONTEXT_LEN: usize = 77;

const CLIP_MEAN: [f32; 3] = [0.48145466, 0.4578275, 0.40821073];
const CLIP_STD: [f32; 3] = [0.26862954, 0.26130258, 0.27577711];

static ORT_ENV: OnceLock<Environment> = OnceLock::new();

pub fn get_ort_env() -> Result<&'static Environment, String> {
    if let Some(env) = ORT_ENV.get() {
        return Ok(env);
    }
    let env = ort::init()
        .with_name("manuu")
        .build()
        .map_err(|e| format!("Failed to initialize ONNX Runtime environment: {e}"))?;
    let _ = ORT_ENV.set(env);
    ORT_ENV
        .get()
        .ok_or_else(|| "Failed to store ONNX Runtime environment".to_string())
}

pub fn l2_normalize(vec: &mut [f32]) {
    let norm_sq: f32 = vec.iter().map(|v| v * v).sum();
    let norm = norm_sq.sqrt();
    if norm > 1e-12 {
        for v in vec.iter_mut() {
            *v /= norm;
        }
    }
}

/// Shortest-edge resize to 256, center crop 256x256, CLIP RGB normalization into [1, 3, 256, 256].
pub fn preprocess_image(img: &DynamicImage) -> Array4<f32> {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    let min_side = w.min(h).max(1) as f32;
    let scale = (VISION_SIZE as f32) / min_side;
    let resized_w = ((w as f32) * scale).round().max(VISION_SIZE as f32) as u32;
    let resized_h = ((h as f32) * scale).round().max(VISION_SIZE as f32) as u32;

    let resized = image::imageops::resize(&rgb, resized_w, resized_h, FilterType::Triangle);
    let x0 = (resized_w.saturating_sub(VISION_SIZE)) / 2;
    let y0 = (resized_h.saturating_sub(VISION_SIZE)) / 2;
    let cropped = image::imageops::crop_imm(&resized, x0, y0, VISION_SIZE, VISION_SIZE).to_image();

    let mut tensor = Array4::<f32>::zeros((1, 3, VISION_SIZE as usize, VISION_SIZE as usize));
    for y in 0..VISION_SIZE {
        for x in 0..VISION_SIZE {
            let px = cropped.get_pixel(x, y);
            for c in 0..3 {
                let normalized = ((px[c] as f32) / 255.0 - CLIP_MEAN[c]) / CLIP_STD[c];
                tensor[[0, c, y as usize, x as usize]] = normalized;
            }
        }
    }
    tensor
}

pub struct VisionEmbedder {
    session: Session,
    input_name: String,
}

impl VisionEmbedder {
    pub fn load(vision_model_path: &Path) -> Result<Self, String> {
        let env = get_ort_env()?;
        let session = Session::builder(env)
            .map_err(|e| format!("Failed to create vision ORT builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("Failed to configure vision ORT optimization: {e}"))?
            .with_intra_threads(2)
            .map_err(|e| format!("Failed to configure vision ORT threads: {e}"))?
            .commit_from_file(vision_model_path)
            .map_err(|e| format!("Failed to load vision model {:?}: {e}", vision_model_path))?;

        let input_name = session
            .inputs()
            .first()
            .map(|inp| inp.name().to_string())
            .ok_or_else(|| "Vision model has no inputs".to_string())?;

        Ok(Self {
            session,
            input_name,
        })
    }

    pub fn embed_image_file(&mut self, image_path: &Path) -> Result<Vec<f32>, String> {
        let img = image::open(image_path)
            .map_err(|e| format!("Failed to decode image {:?}: {e}", image_path))?;
        let tensor = preprocess_image(&img);
        let input_ref = TensorRef::from_array_view(&tensor)
            .map_err(|e| format!("Failed to wrap vision tensor: {e}"))?;

        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => input_ref])
            .map_err(|e| format!("Vision ONNX inference failed: {e}"))?;

        let (_shape, raw) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("Failed to extract vision embedding tensor: {e}"))?;

        if raw.len() < EMBEDDING_DIM {
            return Err(format!(
                "Expected {EMBEDDING_DIM}-dim embedding, got {}",
                raw.len()
            ));
        }

        let mut vec = raw[..EMBEDDING_DIM].to_vec();
        l2_normalize(&mut vec);
        Ok(vec)
    }
}

pub struct TextEmbedder {
    session: Session,
    input_name: String,
    tokenizer: Tokenizer,
}

impl TextEmbedder {
    pub fn load(text_model_path: &Path, tokenizer_path: &Path) -> Result<Self, String> {
        let env = get_ort_env()?;
        let tokenizer = tokenizers::from_file(tokenizer_path)
            .map_err(|e| format!("Failed to load tokenizer {:?}: {e}", tokenizer_path))?;

        let session = Session::builder(env)
            .map_err(|e| format!("Failed to create text ORT builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("Failed to configure text ORT optimization: {e}"))?
            .with_intra_threads(2)
            .map_err(|e| format!("Failed to configure text ORT threads: {e}"))?
            .commit_from_file(text_model_path)
            .map_err(|e| format!("Failed to load text model {:?}: {e}", text_model_path))?;

        let input_name = session
            .inputs()
            .first()
            .map(|inp| inp.name().to_string())
            .ok_or_else(|| "Text model has no inputs".to_string())?;

        Ok(Self {
            session,
            input_name,
            tokenizer,
        })
    }

    pub fn embed_text(&mut self, query: &str) -> Result<Vec<f32>, String> {
        let encodings = self
            .tokenizer
            .encode(query, &EncodeOptions::default())
            .wait()
            .map_err(|e| format!("Tokenization failed: {e}"))?;

        let first = encodings
            .first()
            .ok_or_else(|| "Tokenizer produced no encoding".to_string())?;

        let mut token_ids = Array2::<i64>::zeros((1, TEXT_CONTEXT_LEN));
        for (idx, id) in first.ids().iter().take(TEXT_CONTEXT_LEN).enumerate() {
            token_ids[[0, idx]] = *id as i64;
        }

        let input_ref = TensorRef::from_array_view(&token_ids)
            .map_err(|e| format!("Failed to wrap text token tensor: {e}"))?;

        let outputs = self
            .session
            .run(ort::inputs![self.input_name.as_str() => input_ref])
            .map_err(|e| format!("Text ONNX inference failed: {e}"))?;

        let (_shape, raw) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("Failed to extract text embedding tensor: {e}"))?;

        if raw.len() < EMBEDDING_DIM {
            return Err(format!(
                "Expected {EMBEDDING_DIM}-dim text embedding, got {}",
                raw.len()
            ));
        }

        let mut vec = raw[..EMBEDDING_DIM].to_vec();
        l2_normalize(&mut vec);
        Ok(vec)
    }
}

/// Lazily loads the quantized text encoder when the command bar searches and drops it
/// on command bar hide so idle RAM stays flat.
pub struct TextEmbedderCache {
    text_model_path: std::path::PathBuf,
    tokenizer_path: std::path::PathBuf,
    inner: Mutex<Option<TextEmbedder>>,
}

impl TextEmbedderCache {
    pub fn new(text_model_path: std::path::PathBuf, tokenizer_path: std::path::PathBuf) -> Self {
        Self {
            text_model_path,
            tokenizer_path,
            inner: Mutex::new(None),
        }
    }

    pub fn try_embed(&self, query: &str) -> Option<Vec<f32>> {
        if !self.text_model_path.is_file() || !self.tokenizer_path.is_file() {
            return None;
        }

        let mut guard = self.inner.lock().ok()?;
        if guard.is_none() {
            match TextEmbedder::load(&self.text_model_path, &self.tokenizer_path) {
                Ok(embedder) => *guard = Some(embedder),
                Err(err) => {
                    eprintln!("[manuu] Failed to load text embedder: {err}");
                    return None;
                }
            }
        }

        guard
            .as_mut()
            .and_then(|embedder| embedder.embed_text(query).ok())
    }

    pub fn unload(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            *guard = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocess_image_produces_256x256_nchw_normalized_tensor() {
        let img = DynamicImage::new_rgb8(400, 300);
        let tensor = preprocess_image(&img);
        assert_eq!(tensor.shape(), &[1, 3, 256, 256]);

        let mut vec = vec![3.0f32, 4.0f32];
        l2_normalize(&mut vec);
        assert!((vec[0] - 0.6).abs() < 1e-5);
        assert!((vec[1] - 0.8).abs() < 1e-5);
    }
}
