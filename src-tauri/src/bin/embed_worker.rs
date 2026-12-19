use manuu_lib::db;
use manuu_lib::embeddings::{TextEmbedder, VisionEmbedder, MODEL_NAME};
use manuu_lib::models::ModelPaths;
use std::path::{Path, PathBuf};

fn parse_args() -> (Option<PathBuf>, Option<PathBuf>, usize) {
    let mut db_path: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut batch_size: usize = 24;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => {
                if let Some(val) = args.next() {
                    db_path = Some(PathBuf::from(val));
                }
            }
            "--data-dir" => {
                if let Some(val) = args.next() {
                    data_dir = Some(PathBuf::from(val));
                }
            }
            "--batch" => {
                if let Some(val) = args.next() {
                    if let Ok(parsed) = val.parse::<usize>() {
                        batch_size = parsed.clamp(1, 200);
                    }
                }
            }
            _ => {}
        }
    }

    (db_path, data_dir, batch_size)
}

fn default_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("com.manuu.app"))
}

fn main() {
    let (db_arg, data_arg, batch_size) = parse_args();

    let data_dir = data_arg
        .or_else(default_data_dir)
        .expect("Unable to resolve app local data directory");
    let db_path = db_arg.unwrap_or_else(|| data_dir.join("memory.db"));

    if !db_path.is_file() {
        return;
    }

    let model_paths = ModelPaths::from_data_dir(&data_dir);
    if !model_paths.vision_model.is_file() && !model_paths.text_model.is_file() {
        return;
    }

    let started = std::time::Instant::now();
    let conn = match db::open_wal_connection(&db_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[embed-worker] Failed to open database: {e}");
            return;
        }
    };

    let pending_captures = db::get_unembedded_captures(&conn, batch_size).unwrap_or_default();
    let pending_chunks = db::get_unembedded_file_chunks(&conn, batch_size).unwrap_or_default();

    if pending_captures.is_empty() && pending_chunks.is_empty() {
        return;
    }

    let needs_vision = !pending_captures.is_empty()
        || pending_chunks.iter().any(|c| c.file_type == "image");
    let needs_text = pending_chunks.iter().any(|c| c.file_type != "image");

    let mut vision_embedder = if needs_vision && model_paths.vision_model.is_file() {
        match VisionEmbedder::load(&model_paths.vision_model) {
            Ok(e) => Some(e),
            Err(err) => {
                eprintln!("[embed-worker] Failed to load vision model: {err}");
                None
            }
        }
    } else {
        None
    };

    let mut text_embedder =
        if needs_text && model_paths.text_model.is_file() && model_paths.tokenizer.is_file() {
            match TextEmbedder::load(&model_paths.text_model, &model_paths.tokenizer) {
                Ok(e) => Some(e),
                Err(err) => {
                    eprintln!("[embed-worker] Failed to load text model: {err}");
                    None
                }
            }
        } else {
            None
        };

    let mut embedded_captures = 0usize;
    if let Some(vis) = vision_embedder.as_mut() {
        for (capture_id, image_path_str) in pending_captures {
            let image_path = Path::new(&image_path_str);
            if !image_path.is_file() {
                let _ = db::mark_capture_embedded_skipped(&conn, capture_id);
                continue;
            }

            match vis.embed_image_file(image_path) {
                Ok(vec) => {
                    if let Err(err) = db::save_capture_embedding(&conn, capture_id, MODEL_NAME, &vec)
                    {
                        eprintln!(
                            "[embed-worker] Failed to save capture embedding for {capture_id}: {err}"
                        );
                    } else {
                        embedded_captures += 1;
                    }
                }
                Err(err) => {
                    eprintln!("[embed-worker] Skipping capture {capture_id}: {err}");
                    let _ = db::mark_capture_embedded_skipped(&conn, capture_id);
                }
            }
        }
    }

    let mut embedded_chunks = 0usize;
    for chunk in pending_chunks {
        if chunk.file_type == "image" {
            let Some(vis) = vision_embedder.as_mut() else {
                continue;
            };
            let img_path = Path::new(&chunk.file_path);
            if !img_path.is_file() {
                let _ = db::mark_file_chunk_embedded_skipped(&conn, chunk.chunk_id);
                continue;
            }
            match vis.embed_image_file(img_path) {
                Ok(vec) => {
                    if let Err(err) = db::save_file_chunk_embedding(&conn, chunk.chunk_id, &vec) {
                        eprintln!(
                            "[embed-worker] Failed to save image chunk embedding {}: {err}",
                            chunk.chunk_id
                        );
                    } else {
                        embedded_chunks += 1;
                    }
                }
                Err(err) => {
                    eprintln!("[embed-worker] Skipping image chunk {}: {err}", chunk.chunk_id);
                    let _ = db::mark_file_chunk_embedded_skipped(&conn, chunk.chunk_id);
                }
            }
        } else {
            let Some(txt) = text_embedder.as_mut() else {
                continue;
            };
            let file_name = Path::new(&chunk.file_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let input_text = if chunk.content_text.trim().is_empty() {
                file_name.to_string()
            } else {
                format!("{file_name} {}", chunk.content_text)
            };

            match txt.embed_text(&input_text) {
                Ok(vec) => {
                    if let Err(err) = db::save_file_chunk_embedding(&conn, chunk.chunk_id, &vec) {
                        eprintln!(
                            "[embed-worker] Failed to save text chunk embedding {}: {err}",
                            chunk.chunk_id
                        );
                    } else {
                        embedded_chunks += 1;
                    }
                }
                Err(err) => {
                    eprintln!("[embed-worker] Skipping text chunk {}: {err}", chunk.chunk_id);
                    let _ = db::mark_file_chunk_embedded_skipped(&conn, chunk.chunk_id);
                }
            }
        }
    }

    let elapsed_ms = started.elapsed().as_millis();
    let total_indexed = embedded_captures + embedded_chunks;
    let _ = db::set_setting(&conn, "last_worker_run_at", &chrono::Utc::now().to_rfc3339());
    let _ = db::set_setting(&conn, "last_worker_duration_ms", &elapsed_ms.to_string());
    let _ = db::set_setting(&conn, "last_worker_items", &total_indexed.to_string());

    if total_indexed > 0 {
        eprintln!(
            "[embed-worker] Indexed {embedded_captures} captures and {embedded_chunks} file chunks in {elapsed_ms} ms; exiting."
        );
    }
}
