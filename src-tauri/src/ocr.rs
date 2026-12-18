#[cfg(windows)]
mod imp {
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Security::Cryptography::CryptographicBuffer;

    pub struct OfflineOcr {
        engine: OcrEngine,
    }

    impl OfflineOcr {
        pub fn new() -> Result<Self, String> {
            let engine = OcrEngine::TryCreateFromUserProfileLanguages()
                .map_err(|e| format!("Failed to initialize Windows OcrEngine: {e}"))?;
            Ok(Self { engine })
        }

        pub fn recognize_rgba(&self, width: u32, height: u32, rgba: &[u8]) -> Result<String, String> {
            if width == 0 || height == 0 || rgba.is_empty() {
                return Ok(String::new());
            }

            let max_dim = OcrEngine::MaxImageDimension().unwrap_or(4096);
            if width > max_dim || height > max_dim {
                return Err(format!(
                    "Image dimensions {width}x{height} exceed Windows OCR max dimension {max_dim}"
                ));
            }

            // Windows.Media.Ocr requires Bgra8 (or Gray8); convert RGBA -> BGRA.
            let mut bgra = Vec::with_capacity(rgba.len());
            for chunk in rgba.chunks_exact(4) {
                bgra.push(chunk[2]); // B
                bgra.push(chunk[1]); // G
                bgra.push(chunk[0]); // R
                bgra.push(255);      // A (opaque)
            }

            let buffer = CryptographicBuffer::CreateFromByteArray(&bgra)
                .map_err(|e| format!("CryptographicBuffer::CreateFromByteArray failed: {e}"))?;

            let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
                &buffer,
                BitmapPixelFormat::Bgra8,
                width as i32,
                height as i32,
                BitmapAlphaMode::Premultiplied,
            )
            .map_err(|e| format!("SoftwareBitmap::CreateCopyWithAlphaFromBuffer failed: {e}"))?;

            let async_op = self
                .engine
                .RecognizeAsync(&bitmap)
                .map_err(|e| format!("OcrEngine::RecognizeAsync failed: {e}"))?;

            let result = async_op
                .get()
                .map_err(|e| format!("OcrEngine async recognition failed: {e}"))?;

            let _ = bitmap.Close();

            let lines = result
                .Lines()
                .map_err(|e| format!("OcrResult::Lines failed: {e}"))?;

            let mut out = Vec::new();
            for line in lines {
                if let Ok(text) = line.Text() {
                    let s = text.to_string();
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                }
            }

            Ok(out.join("\n"))
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub struct OfflineOcr;

    impl OfflineOcr {
        pub fn new() -> Result<Self, String> {
            Ok(Self)
        }

        pub fn recognize_rgba(
            &self,
            _width: u32,
            _height: u32,
            _rgba: &[u8],
        ) -> Result<String, String> {
            Ok(String::new())
        }
    }
}

pub use imp::OfflineOcr;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    #[test]
    fn ocr_engine_recognizes_bgra8_buffer_without_error() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let ocr = OfflineOcr::new().expect("OcrEngine should initialize");
        let blank = vec![255u8; 64 * 64 * 4];
        let text = ocr
            .recognize_rgba(64, 64, &blank)
            .expect("recognize_rgba should succeed on Bgra8");
        assert!(text.is_empty());
    }
}
