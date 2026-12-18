use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};

pub trait SttEngine: Send {
    fn recognize_once(&mut self, timeout_ms: u64) -> Result<String, String>;
}

#[derive(Clone, Default)]
pub struct VoiceControl {
    listening: Arc<AtomicBool>,
}

impl VoiceControl {
    pub fn new() -> Self {
        Self {
            listening: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn try_begin(&self) -> bool {
        self.listening
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn finish(&self) {
        self.listening.store(false, Ordering::SeqCst);
    }

    pub fn is_listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }
}

#[cfg(windows)]
pub struct WindowsSpeechStt;

#[cfg(windows)]
impl WindowsSpeechStt {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
impl SttEngine for WindowsSpeechStt {
    fn recognize_once(&mut self, timeout_ms: u64) -> Result<String, String> {
        use windows::Foundation::TimeSpan;
        use windows::Media::SpeechRecognition::{
            SpeechRecognitionResultStatus, SpeechRecognizer,
        };
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }

        let recognizer = SpeechRecognizer::new().map_err(|e| {
            format!(
                "Speech recognizer unavailable (check microphone / Windows Speech settings): {e}"
            )
        })?;

        let result = (|| -> Result<String, String> {
            if let Ok(timeouts) = recognizer.Timeouts() {
                let initial = TimeSpan {
                    Duration: (timeout_ms.max(2000) as i64) * 10_000,
                };
                let _ = timeouts.SetInitialSilenceTimeout(initial);
                let _ = timeouts.SetEndSilenceTimeout(TimeSpan {
                    Duration: 900 * 10_000,
                });
            }

            let compile_op = recognizer
                .CompileConstraintsAsync()
                .map_err(|e| format!("Failed to compile speech constraints: {e}"))?;
            compile_op
                .get()
                .map_err(|e| format!("Speech constraint compilation failed: {e}"))?;

            let rec_op = recognizer
                .RecognizeAsync()
                .map_err(|e| format!("Failed to start speech recognition: {e}"))?;
            let rec_result = rec_op.get().map_err(|e| {
                let msg = e.to_string();
                if msg.contains("0x80045509") {
                    "Windows Speech Recognition privacy setting is disabled.".to_string()
                } else {
                    format!("Speech recognition failed: {msg}")
                }
            })?;

            let status = rec_result
                .Status()
                .map_err(|e| format!("Failed to read speech status: {e}"))?;

            if status != SpeechRecognitionResultStatus::Success {
                return Err(match status {
                    SpeechRecognitionResultStatus::TimeoutExceeded => {
                        "No speech detected (timed out).".to_string()
                    }
                    SpeechRecognitionResultStatus::MicrophoneUnavailable => {
                        "Microphone unavailable.".to_string()
                    }
                    SpeechRecognitionResultStatus::UserCanceled => {
                        "Voice input cancelled.".to_string()
                    }
                    _ => "Could not recognize speech.".to_string(),
                });
            }

            let text = rec_result
                .Text()
                .map_err(|e| format!("Failed to read recognized text: {e}"))?
                .to_string();

            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                Err("No speech detected.".to_string())
            } else {
                Ok(trimmed)
            }
        })();

        // Always close the recognizer immediately to release microphone & WinRT memory.
        let _ = recognizer.Close();
        result
    }
}

#[cfg(not(windows))]
pub struct WindowsSpeechStt;

#[cfg(not(windows))]
impl WindowsSpeechStt {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(windows))]
impl SttEngine for WindowsSpeechStt {
    fn recognize_once(&mut self, _timeout_ms: u64) -> Result<String, String> {
        Err("Windows Speech Recognition is only supported on Windows.".to_string())
    }
}

/// Spawns a single-shot push-to-talk recognition session, emitting `"voice-listening-started"`,
/// then `"voice-transcript"` or `"voice-error"` when done.
pub fn trigger_push_to_talk(app: AppHandle, control: VoiceControl) {
    if !control.try_begin() {
        return;
    }

    let _ = app.emit("voice-listening-started", ());

    let _ = std::thread::Builder::new()
        .name("manuu-voice".to_string())
        .spawn(move || {
            let mut stt = WindowsSpeechStt::new();
            let outcome = stt.recognize_once(6500);
            control.finish();

            match outcome {
                Ok(transcript) => {
                    let _ = app.emit("voice-transcript", transcript);
                }
                Err(err) => {
                    let _ = app.emit("voice-error", err);
                }
            }
        });
}
