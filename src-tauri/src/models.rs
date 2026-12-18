use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const HF_BASE_URL: &str = "https://huggingface.co/felixhrdyn/mobileclip2-s0-onnx/resolve/main";
const MODEL_SUBDIR: &str = "models/mobileclip2-s0";

pub const VISION_MODEL_FILE: &str = "vision_model.onnx";
pub const TEXT_MODEL_FILE: &str = "text_model_quantized.onnx";
pub const TOKENIZER_FILE: &str = "tokenizer.json";

#[derive(Debug, Clone)]
pub struct ModelPaths {
    pub dir: PathBuf,
    pub vision_model: PathBuf,
    pub text_model: PathBuf,
    pub tokenizer: PathBuf,
}

impl ModelPaths {
    pub fn from_data_dir(app_local_data_dir: &Path) -> Self {
        let dir = app_local_data_dir.join(MODEL_SUBDIR);
        Self {
            vision_model: dir.join(VISION_MODEL_FILE),
            text_model: dir.join(TEXT_MODEL_FILE),
            tokenizer: dir.join(TOKENIZER_FILE),
            dir,
        }
    }

    pub fn is_ready(&self) -> bool {
        file_non_empty(&self.vision_model)
            && file_non_empty(&self.text_model)
            && file_non_empty(&self.tokenizer)
    }
}

fn file_non_empty(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// Downloads MobileCLIP2-S0 ONNX artifacts into `<app_local_data>/models/mobileclip2-s0/`
/// using streaming writes to `.part` files before atomic rename.
pub fn ensure_models_downloaded(app_local_data_dir: &Path) -> Result<ModelPaths, String> {
    let paths = ModelPaths::from_data_dir(app_local_data_dir);
    fs::create_dir_all(&paths.dir)
        .map_err(|e| format!("Failed to create model directory {:?}: {e}", paths.dir))?;

    if paths.is_ready() {
        return Ok(paths);
    }

    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(600))
        .user_agent("manuu-local-memory/0.1")
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {e}"))?;

    let artifacts = [
        (TOKENIZER_FILE, &paths.tokenizer),
        (TEXT_MODEL_FILE, &paths.text_model),
        (VISION_MODEL_FILE, &paths.vision_model),
    ];

    for (filename, dest_path) in artifacts {
        if file_non_empty(dest_path) {
            continue;
        }
        download_file_streaming(&client, filename, dest_path)?;
    }

    Ok(paths)
}

fn download_file_streaming(
    client: &reqwest::blocking::Client,
    filename: &str,
    dest_path: &Path,
) -> Result<(), String> {
    let url = format!("{HF_BASE_URL}/{filename}");
    let part_path = dest_path.with_extension("part");

    let mut resp = client
        .get(&url)
        .send()
        .map_err(|e| format!("Failed to request {url}: {e}"))?
        .error_for_status()
        .map_err(|e| format!("HTTP error downloading {url}: {e}"))?;

    {
        let mut out = File::create(&part_path)
            .map_err(|e| format!("Failed to create temp model file {:?}: {e}", part_path))?;
        io::copy(&mut resp, &mut out)
            .map_err(|e| format!("Failed while streaming {filename}: {e}"))?;
        out.sync_all()
            .map_err(|e| format!("Failed to flush {filename}: {e}"))?;
    }

    if dest_path.exists() {
        let _ = fs::remove_file(dest_path);
    }

    fs::rename(&part_path, dest_path).map_err(|e| {
        let _ = fs::remove_file(&part_path);
        format!("Failed to finalize model file {:?}: {e}", dest_path)
    })?;

    Ok(())
}
