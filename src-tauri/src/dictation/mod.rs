//! Push-to-talk dictation (VRT-58, decision-11): hold the dictation shortcut, speak, release.
//! Manent records the mic only, transcribes it with the local engine and puts the text on the
//! clipboard; a notification says it is ready to paste. Nothing is stored: no meeting, no
//! speakers, and the audio stays in memory (the engine helper reads it from a WAV file in the
//! user's runtime directory, which is RAM, and that file is removed straight after).
//!
//! With auto-paste on (VRT-59, Linux) the text is typed where the cursor is instead, through
//! the RemoteDesktop portal (`autopaste.rs`); characters the keyboard layout can't type are
//! pasted through the Clipboard portal, and the previous clipboard text is put back.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::audio::{self, AudioSource, CpalSource, SourceKind};
use crate::commands::{RecorderState, SOURCES_SETTING, resolve_sources};
use crate::db::Db;
use crate::engine::{self, Engine, EngineManager};
use crate::live::downmix;

#[cfg(target_os = "linux")]
mod autopaste;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(not(target_os = "linux"))]
mod other;
#[cfg(not(target_os = "linux"))]
use other as platform;

/// A press shorter than this is a slip of the finger, not dictation.
pub const MIN_HOLD: Duration = Duration::from_millis(300);
/// Dictation stops by itself after this long, in case the release never arrives.
pub const MAX_HOLD: Duration = Duration::from_secs(5 * 60);
/// How often the capture thread empties the mic's ring.
const POLL: Duration = Duration::from_millis(20);
/// The notification's id: each one replaces the last.
const NOTIFICATION: &str = "dictation";
/// Settings keys (VRT-59): auto-paste on, the paste key, and the portal's restore token.
pub const AUTOPASTE_SETTING: &str = "dictation.autopaste";
pub const PASTE_KEY_SETTING: &str = "dictation.paste_key";
const PASTE_TOKEN_SETTING: &str = "dictation.paste_token";

/// The key that pastes in the focused app (decision-11): Ctrl+V in most apps, Ctrl+Shift+V
/// in terminals. A Wayland app can't see which window has focus, so the user picks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PasteKey {
    #[default]
    CtrlV,
    CtrlShiftV,
}

/// Auto-paste as Settings shows it (event `dictation:paste`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct PasteStatus {
    /// This system can paste automatically.
    pub supported: bool,
    pub enabled: bool,
    pub key: PasteKey,
    /// Why it could not be turned on, or turned itself off.
    pub error: Option<String>,
}

/// What a press of the dictation key does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// Start listening (this dictation's number).
    Listen(u64),
    /// A meeting is being recorded: dictation isn't available (decision-11).
    Blocked,
    /// Still listening or transcribing the last dictation.
    Busy,
}

/// What a release (or the time limit) does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Release {
    /// Stop listening and transcribe.
    Transcribe,
    /// Released too soon: stop listening, do nothing.
    TooShort,
    /// Not listening (or a different dictation's time limit).
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Listening { id: u64, since: Instant },
    Transcribing,
}

/// The hold logic: press starts listening, release stops it; repeats are filtered out before.
#[derive(Debug)]
pub struct Hold {
    state: State,
    next: u64,
}

impl Default for Hold {
    fn default() -> Self {
        Hold {
            state: State::Idle,
            next: 1,
        }
    }
}

impl Hold {
    pub fn press(&mut self, now: Instant, recording_meeting: bool) -> Press {
        match self.state {
            State::Idle if recording_meeting => Press::Blocked,
            State::Idle => {
                let id = self.next;
                self.next += 1;
                self.state = State::Listening { id, since: now };
                Press::Listen(id)
            }
            _ => Press::Busy,
        }
    }

    /// The key went up.
    pub fn release(&mut self, now: Instant) -> Release {
        match self.state {
            State::Listening { since, .. } if now.duration_since(since) < MIN_HOLD => {
                self.state = State::Idle;
                Release::TooShort
            }
            State::Listening { .. } => {
                self.state = State::Transcribing;
                Release::Transcribe
            }
            _ => Release::Ignore,
        }
    }

    /// Dictation `id` reached MAX_HOLD.
    pub fn time_up(&mut self, id: u64) -> Release {
        match self.state {
            State::Listening { id: current, .. } if current == id => {
                self.state = State::Transcribing;
                Release::Transcribe
            }
            _ => Release::Ignore,
        }
    }

    /// Listening failed before it started (no mic, no engine).
    pub fn abort(&mut self) {
        self.state = State::Idle;
    }

    /// The text is on the clipboard (or it failed): ready for the next one.
    pub fn done(&mut self) {
        self.state = State::Idle;
    }
}

/// What one dictation heard.
struct Heard {
    /// Seconds of audio.
    seconds: f64,
    text: String,
}

/// The mic on its own thread, feeding a transcriber thread that transcribes the speech in
/// pieces while the key is held (VRT-60), so after the release only the rest is left.
struct Capture {
    stop: Arc<AtomicBool>,
    mic: std::thread::JoinHandle<Result<usize, String>>,
    words: std::thread::JoinHandle<Result<String, String>>,
}

impl Capture {
    fn start(db: Db, engine: InMemory) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<f32>>();
        let words = std::thread::Builder::new()
            .name("manent-dictation-words".into())
            .spawn(move || transcribe_pieces(engine, rx))
            .map_err(|e| e.to_string())?;
        let mic = std::thread::Builder::new()
            .name("manent-dictation".into())
            .spawn(move || capture(&db, &stopped, &tx))
            .map_err(|e| e.to_string())?;
        Ok(Capture { stop, mic, words })
    }

    /// Stop listening and wait for the rest of the text.
    fn finish(self) -> Result<Heard, String> {
        self.stop.store(true, Ordering::Relaxed);
        let samples = self
            .mic
            .join()
            .map_err(|_| "the microphone thread failed".to_string());
        // The mic thread dropped its sender: the transcriber does the rest and ends.
        let text = self
            .words
            .join()
            .map_err(|_| "the transcription thread failed".to_string())?;
        Ok(Heard {
            seconds: samples?? as f64 / engine::SAMPLE_RATE as f64,
            text: text?,
        })
    }
}

/// The rest after the release is transcribed from this length on (shorter is a click).
const MIN_REST: usize = engine::SAMPLE_RATE as usize / 10;
/// How the speech is cut into pieces while the key is held (VRT-60).
#[derive(Debug, Clone, Copy)]
struct Pieces {
    /// A piece ends in the first pause after `min_s`...
    min_s: f64,
    /// ...that is at least this long...
    pause_ms: usize,
    /// ...or by `max_s` at the quietest spot.
    max_s: f64,
}

/// Measured on the NL and EN fixtures (VRT-60): cutting only in pauses of 300 ms keeps
/// words and sentences whole (2-6 s pieces in 160 ms pauses split "wegens moord"), so the
/// pieces are as accurate as the whole recording, and only the last sentence is left.
const PIECES: Pieces = Pieces {
    min_s: 3.0,
    pause_ms: 300,
    max_s: 12.0,
};

impl Pieces {
    fn chunker(self) -> crate::live::Chunker {
        let rate = engine::SAMPLE_RATE as f64;
        crate::live::Chunker::with_bounds(
            (self.min_s * rate) as usize,
            (self.max_s * rate) as usize,
            self.pause_ms,
        )
    }
}

/// Wake the engine as soon as the key goes down, while the user speaks: it starts the helper
/// if it isn't running and warms it after a quiet spell, so the first piece and the rest
/// after the release don't pay for that (VRT-60: the first dictation after a start or 20
/// minutes idle took 0.6 s instead of 0.17 s). The mic's audio waits in the channel.
fn warm_up(engine: &InMemory) {
    let started = Instant::now();
    // Half a second of faint noise: never words.
    let mut x = 1u32;
    let noise: Vec<f32> = (0..engine::SAMPLE_RATE as usize / 2)
        .map(|_| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((x >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.002
        })
        .collect();
    let result = tauri::async_runtime::block_on(engine.transcribe_chunk(&noise));
    eprintln!(
        "dictation: engine ready {} ms after the press{}",
        started.elapsed().as_millis(),
        result.err().map(|e| format!(" ({e})")).unwrap_or_default()
    );
}

/// Transcribe the 16 kHz audio from `rx` in pieces as it comes; returns the whole text.
fn transcribe_pieces(
    engine: InMemory,
    rx: std::sync::mpsc::Receiver<Vec<f32>>,
) -> Result<String, String> {
    transcribe_pieces_with(PIECES, engine, rx)
}

fn transcribe_pieces_with(
    pieces: Pieces,
    engine: InMemory,
    rx: std::sync::mpsc::Receiver<Vec<f32>>,
) -> Result<String, String> {
    warm_up(&engine);
    let mut transcriber = crate::live::ChunkedTranscriber::with_chunker(engine, pieces.chunker());
    let mut words = Vec::new();
    let error = Mutex::new(None);
    let mut add = |w: Vec<engine::transcript::Word>| words.extend(w);
    let on_error = |e: String| {
        lock(&error).get_or_insert(e);
    };
    for pcm in rx {
        transcriber.push(&pcm, &mut add, &on_error);
    }
    transcriber.finish(MIN_REST, &mut add, &on_error);
    if let Some(e) = lock(&error).take()
        && words.is_empty()
    {
        return Err(e);
    }
    Ok(words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" "))
}

/// The engine, with the audio of each piece in a WAV file in the user's runtime directory,
/// which is RAM, removed straight after (the meeting chunks use the data folder).
#[derive(Clone)]
struct InMemory {
    engine: EngineManager,
    dir: PathBuf,
}

impl Engine for InMemory {
    async fn transcribe_chunk(&self, samples: &[f32]) -> Result<engine::Transcript, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let wav = self.dir.join(format!(
            "manent-dictation-{}-{}.wav",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        engine::write_wav(&wav, samples)?;
        let result = self.engine.transcribe_words(&wav).await;
        let _ = std::fs::remove_file(&wav);
        result
    }

    async fn transcribe_file(
        &self,
        wav: &std::path::Path,
    ) -> Result<engine::FileTranscript, String> {
        self.engine.transcribe_file(wav).await
    }

    async fn transcribe_words(&self, wav: &std::path::Path) -> Result<engine::Transcript, String> {
        self.engine.transcribe_words(wav).await
    }

    async fn speaker_profiles(&self, wav: &std::path::Path) -> Result<engine::Diarization, String> {
        self.engine.speaker_profiles(wav).await
    }
}

/// Record the mic chosen in Settings > Sources (or the default one) until `stop`, sending
/// 16 kHz mono to `tx`. Returns the number of samples.
fn capture(
    db: &Db,
    stop: &AtomicBool,
    tx: &std::sync::mpsc::Sender<Vec<f32>>,
) -> Result<usize, String> {
    let configured: Option<Vec<String>> =
        tauri::async_runtime::block_on(db.get_setting(SOURCES_SETTING))
            .ok()
            .flatten();
    let available = audio::list_sources().map_err(|e| e.to_string())?;
    let mic = |configured: Option<&[String]>| {
        resolve_sources(&available, configured)
            .into_iter()
            .find(|s| s.kind == SourceKind::Mic)
    };
    // A configuration without a mic still means the default mic.
    let mic = mic(configured.as_deref())
        .or_else(|| mic(None))
        .ok_or("no microphone found")?;
    let (mut source, mut ring) = CpalSource::open(mic).map_err(|e| e.to_string())?;
    let format = source.format();
    source.start().map_err(|e| e.to_string())?;
    let mut resampler =
        audio::resample::StreamResampler::new(format.sample_rate, engine::SAMPLE_RATE);
    let (mut raw, mut mono) = (Vec::new(), Vec::new());
    let mut total = 0;
    let mut send = |out: Vec<f32>| {
        total += out.len();
        if !out.is_empty() {
            let _ = tx.send(out);
        }
    };
    let mut drain = |ring: &mut audio::RingReader| {
        let mut out = Vec::new();
        ring.drain_into(&mut raw);
        downmix(&raw, format.channels, &mut mono);
        resampler.process(&mono, &mut out);
        raw.clear();
        mono.clear();
        out
    };
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        send(drain(&mut ring));
    }
    let _ = source.stop();
    let mut out = drain(&mut ring);
    resampler.finish(&mut out);
    send(out);
    Ok(total)
}

/// Dictation's state (managed).
#[derive(Default)]
pub struct Dictation {
    hold: Mutex<Hold>,
    capture: Mutex<Option<Capture>>,
    /// The auto-paste session while auto-paste is on.
    paste: tokio::sync::Mutex<Option<platform::AutoPaste>>,
    paste_status: Mutex<PasteStatus>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Show a notification (replacing the previous dictation notification).
fn notify(title: &str, body: &str) {
    eprintln!("dictation: notification: {title}");
    let (title, body) = (title.to_string(), body.to_string());
    tauri::async_runtime::spawn(async move {
        if let Err(e) = platform::notify(NOTIFICATION, &title, &body).await {
            eprintln!("dictation: notification failed: {e}");
        }
    });
}

/// The dictation key went down.
pub fn pressed(app: &AppHandle) {
    let state = app.state::<Dictation>();
    let recording = app.state::<RecorderState>().is_recording();
    let press = lock(&state.hold).press(Instant::now(), recording);
    let id = match press {
        Press::Listen(id) => id,
        Press::Blocked => {
            notify(
                "Dictation isn't available while recording",
                "Stop the meeting recording to dictate.",
            );
            return;
        }
        Press::Busy => return,
    };
    let status = app.state::<EngineManager>().status();
    if !(status.engine_installed && status.model_installed) {
        lock(&state.hold).abort();
        notify(
            "Dictation needs the transcription engine",
            "Download it in Manent's Settings > Transcription.",
        );
        return;
    }
    let engine = InMemory {
        engine: app.state::<EngineManager>().inner().clone(),
        dir: runtime_dir(app),
    };
    match Capture::start(app.state::<Db>().inner().clone(), engine) {
        Ok(c) => *lock(&state.capture) = Some(c),
        Err(e) => {
            lock(&state.hold).abort();
            notify("Dictation failed", &e);
            return;
        }
    }
    crate::tray::set_dictating(app, true);
    // Stop by itself if the release never comes.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(MAX_HOLD).await;
        let release = lock(&app.state::<Dictation>().hold).time_up(id);
        if release == Release::Transcribe {
            finish(app);
        }
    });
}

/// The dictation key went up.
pub fn released(app: &AppHandle) {
    let state = app.state::<Dictation>();
    let release = lock(&state.hold).release(Instant::now());
    match release {
        Release::Transcribe => finish(app.clone()),
        Release::TooShort => {
            let capture = lock(&state.capture).take();
            crate::tray::set_dictating(app, false);
            if let Some(c) = capture {
                std::thread::spawn(move || drop(c.finish()));
            }
        }
        Release::Ignore => {}
    }
}

/// Stop listening, wait for the rest of the text, and type it or put it on the clipboard.
fn finish(app: AppHandle) {
    let released = Instant::now();
    tauri::async_runtime::spawn(async move {
        let capture = lock(&app.state::<Dictation>().capture).take();
        crate::tray::set_dictating(&app, false);
        let heard = match capture {
            Some(c) => match tauri::async_runtime::spawn_blocking(move || c.finish()).await {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            },
            None => Err("the microphone wasn't recording".into()),
        };
        match heard {
            Ok(heard) => {
                let text = heard.text.trim().to_string();
                eprintln!(
                    "dictation: {:.1} s of speech, text {} ms after release ({} characters)",
                    heard.seconds,
                    released.elapsed().as_millis(),
                    text.chars().count()
                );
                if text.is_empty() {
                    notify("Nothing was heard", "Hold the key while you speak.");
                } else {
                    deliver(&app, &text).await;
                    eprintln!(
                        "dictation: delivered {} ms after release",
                        released.elapsed().as_millis()
                    );
                }
            }
            Err(e) => notify("Dictation failed", &e),
        }
        lock(&app.state::<Dictation>().hold).done();
    });
}

/// Type the text (auto-paste on) or put it on the clipboard.
async fn deliver(app: &AppHandle, text: &str) {
    let state = app.state::<Dictation>();
    let key = lock(&state.paste_status).key;
    let mut pasted = None;
    for attempt in 0..2 {
        {
            let paste = state.paste.lock().await;
            match paste.as_ref() {
                Some(p) if p.is_alive() => pasted = Some(p.paste(text, key).await),
                Some(_) => pasted = None,
                None => break,
            }
        }
        match &pasted {
            Some(Ok(_)) => break,
            Some(Err(e)) => eprintln!("dictation: pasting failed: {e}"),
            None => eprintln!("dictation: the auto-paste session ended"),
        }
        // The session ended (sharing stopped, screen locked): start it again with the token,
        // which needs no dialog, and try once more.
        if attempt == 0 {
            let db = app.state::<Db>().inner().clone();
            if !state.start_paste(app, &db).await.enabled {
                break;
            }
        }
    }
    match pasted {
        Some(Ok(outcome)) => {
            eprintln!("dictation: pasted ({outcome:?})");
            if outcome == Pasted::NotAsked {
                notify("Ready to paste", &preview(text));
            }
        }
        _ => match platform::copy(text).await {
            Ok(()) => notify("Ready to paste", &preview(text)),
            Err(e) => notify("Dictation failed", &e),
        },
    }
}

/// What auto-paste did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pasted {
    /// Typed; the clipboard wasn't touched.
    Typed,
    /// Pasted, and the previous clipboard text is back.
    Restored,
    /// Pasted; the clipboard had no text before, so the dictated text stays on it.
    Kept,
    /// No app asked for the text (no text field focused): it stays on the clipboard.
    NotAsked,
}

/// Where the audio goes for the engine: the runtime directory is in memory (tmpfs).
fn runtime_dir(app: &AppHandle) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| app.state::<crate::paths::AppPaths>().tmp_dir())
}

impl Dictation {
    fn set_paste_status(&self, app: &AppHandle, f: impl FnOnce(&mut PasteStatus)) -> PasteStatus {
        let status = {
            let mut s = lock(&self.paste_status);
            f(&mut s);
            s.clone()
        };
        let _ = app.emit("dictation:paste", &status);
        status
    }

    /// Start auto-paste (the desktop may ask the user) and remember the restore token; on
    /// failure the setting turns itself off.
    async fn start_paste(&self, app: &AppHandle, db: &Db) -> PasteStatus {
        let mut paste = self.paste.lock().await;
        if let Some(p) = paste.take() {
            p.close().await;
        }
        let token: Option<String> = db.get_setting(PASTE_TOKEN_SETTING).await.ok().flatten();
        let result = platform::AutoPaste::start(token.as_deref()).await;
        let (enabled, error) = match result {
            Ok((p, new_token)) => {
                *paste = Some(p);
                // The token is new after every start; the old one no longer works.
                let _ = db.set_setting(PASTE_TOKEN_SETTING, &new_token).await;
                (true, None)
            }
            Err(e) => {
                eprintln!("dictation: auto-paste: {e}");
                let _ = db.set_setting(PASTE_TOKEN_SETTING, &None::<String>).await;
                (false, Some(e))
            }
        };
        let _ = db.set_setting(AUTOPASTE_SETTING, &enabled).await;
        self.set_paste_status(app, |s| {
            s.enabled = enabled;
            s.error = error;
        })
    }

    /// End the auto-paste session and forget the restore token.
    async fn stop_paste(&self, app: &AppHandle, db: &Db) -> Result<PasteStatus, String> {
        if let Some(p) = self.paste.lock().await.take() {
            p.close().await;
        }
        db.set_setting(PASTE_TOKEN_SETTING, &None::<String>)
            .await
            .map_err(|e| e.to_string())?;
        db.set_setting(AUTOPASTE_SETTING, &false)
            .await
            .map_err(|e| e.to_string())?;
        Ok(self.set_paste_status(app, |s| {
            s.enabled = false;
            s.error = None;
        }))
    }
}

/// At start: the paste key, and auto-paste again if it was on (no dialog with the token).
pub fn start(app: &AppHandle, db: &Db) {
    let (app, db) = (app.clone(), db.clone());
    tauri::async_runtime::spawn(async move {
        let state = app.state::<Dictation>();
        let key: Option<PasteKey> = db.get_setting(PASTE_KEY_SETTING).await.ok().flatten();
        state.set_paste_status(&app, |s| {
            s.supported = platform::AUTOPASTE;
            s.key = key.unwrap_or_default();
        });
        let on: Option<bool> = db.get_setting(AUTOPASTE_SETTING).await.ok().flatten();
        if on == Some(true) && platform::AUTOPASTE {
            state.start_paste(&app, &db).await;
        }
    });
}

#[tauri::command]
pub fn get_dictation_paste(dictation: tauri::State<'_, Dictation>) -> PasteStatus {
    lock(&dictation.paste_status).clone()
}

/// Turn auto-paste on (the desktop asks the first time) or off.
#[tauri::command]
pub async fn set_dictation_paste(
    app: AppHandle,
    dictation: tauri::State<'_, Dictation>,
    db: tauri::State<'_, Db>,
    enabled: bool,
) -> Result<PasteStatus, String> {
    if enabled {
        Ok(dictation.start_paste(&app, &db).await)
    } else {
        dictation.stop_paste(&app, &db).await
    }
}

#[tauri::command]
pub async fn set_paste_key(
    app: AppHandle,
    dictation: tauri::State<'_, Dictation>,
    db: tauri::State<'_, Db>,
    key: PasteKey,
) -> Result<PasteStatus, String> {
    db.set_setting(PASTE_KEY_SETTING, &key)
        .await
        .map_err(|e| e.to_string())?;
    Ok(dictation.set_paste_status(&app, |s| s.key = key))
}

/// The start of the text, for the notification.
pub fn preview(text: &str) -> String {
    const MAX: usize = 120;
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX {
        return flat;
    }
    let cut: String = flat.chars().take(MAX).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn hold_and_release_transcribes() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        let Press::Listen(_) = h.press(t0, false) else {
            panic!("should listen")
        };
        assert_eq!(h.release(at(t0, 2000)), Release::Transcribe);
        // A second release (or a stray one) does nothing.
        assert_eq!(h.release(at(t0, 2100)), Release::Ignore);
        h.done();
        assert!(matches!(h.press(at(t0, 3000), false), Press::Listen(_)));
    }

    #[test]
    fn a_short_press_does_nothing() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        h.press(t0, false);
        assert_eq!(h.release(at(t0, 299)), Release::TooShort);
        assert!(matches!(h.press(at(t0, 400), false), Press::Listen(_)));
        assert_eq!(h.release(at(t0, 700)), Release::Transcribe);
    }

    #[test]
    fn presses_while_busy_are_ignored() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        h.press(t0, false);
        assert_eq!(h.press(at(t0, 100), false), Press::Busy);
        h.release(at(t0, 1000));
        // Still transcribing.
        assert_eq!(h.press(at(t0, 1100), false), Press::Busy);
        assert_eq!(h.release(at(t0, 1200)), Release::Ignore);
    }

    #[test]
    fn blocked_during_a_meeting_recording() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        assert_eq!(h.press(t0, true), Press::Blocked);
        assert_eq!(h.release(at(t0, 1000)), Release::Ignore);
        assert!(matches!(h.press(at(t0, 2000), false), Press::Listen(_)));
    }

    #[test]
    fn the_time_limit_only_ends_its_own_dictation() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        let Press::Listen(first) = h.press(t0, false) else {
            panic!()
        };
        h.release(at(t0, 1000));
        h.done();
        let Press::Listen(second) = h.press(at(t0, 2000), false) else {
            panic!()
        };
        assert_eq!(h.time_up(first), Release::Ignore);
        assert_eq!(h.time_up(second), Release::Transcribe);
        assert_eq!(h.release(at(t0, 3000)), Release::Ignore);
    }

    #[test]
    fn an_aborted_start_frees_the_key() {
        let mut h = Hold::default();
        let t0 = Instant::now();
        h.press(t0, false);
        h.abort();
        assert_eq!(h.release(at(t0, 1000)), Release::Ignore);
        assert!(matches!(h.press(at(t0, 1100), false), Press::Listen(_)));
    }

    #[test]
    fn paste_keys_are_stored_by_name() {
        assert_eq!(
            serde_json::to_string(&PasteKey::CtrlV).unwrap(),
            "\"ctrl-v\""
        );
        assert_eq!(
            serde_json::from_str::<PasteKey>("\"ctrl-shift-v\"").unwrap(),
            PasteKey::CtrlShiftV
        );
        assert_eq!(PasteKey::default(), PasteKey::CtrlV);
    }

    #[test]
    fn previews_are_one_short_line() {
        assert_eq!(preview("Hallo\nwereld "), "Hallo wereld");
        let long = "woord ".repeat(50);
        let p = preview(&long);
        assert!(p.ends_with('…'));
        assert!(p.chars().count() <= 121);
    }
}

/// Dictation in pieces against the whole recording through the real engine (VRT-60):
/// `MANENT_TEST_ENGINE_DATA=<data dir> cargo test --lib -- --ignored dictation::engine_tests --nocapture`
#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::path::Path;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    fn read_wav(path: &Path) -> Vec<f32> {
        hound::WavReader::open(path)
            .unwrap()
            .samples::<i16>()
            .map(|s| s.unwrap() as f32 / 32768.0)
            .collect()
    }

    fn norm(text: &str) -> Vec<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric() && c != '\'')
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn wer(reference: &str, hypothesis: &str) -> f64 {
        let (r, h) = (norm(reference), norm(hypothesis));
        let mut d: Vec<usize> = (0..=h.len()).collect();
        for (i, rw) in r.iter().enumerate() {
            let mut prev = d[0];
            d[0] = i + 1;
            for (j, hw) in h.iter().enumerate() {
                let cur = (d[j + 1] + 1)
                    .min(d[j] + 1)
                    .min(prev + usize::from(rw != hw));
                prev = d[j + 1];
                d[j + 1] = cur;
            }
        }
        d[h.len()] as f64 / r.len().max(1) as f64
    }

    #[test]
    #[ignore = "needs the downloaded engine and model"]
    fn pieces_are_as_good_as_the_whole_and_leave_little_after_the_release() {
        let data = std::env::var_os("MANENT_TEST_ENGINE_DATA").expect("MANENT_TEST_ENGINE_DATA");
        let paths = crate::paths::AppPaths::new(data.into());
        let tmp = paths.tmp_dir();
        let manager = EngineManager::new(paths, |_| {});
        let engine = InMemory {
            engine: manager.clone(),
            dir: tmp,
        };
        // A cold engine: the press starts it (warm_up), while the user speaks.
        let t = Instant::now();
        warm_up(&engine);
        eprintln!(
            "cold engine: started and warm {} ms after the press",
            t.elapsed().as_millis()
        );
        let t = Instant::now();
        warm_up(&engine);
        eprintln!("warm engine: {} ms", t.elapsed().as_millis());
        let truth: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fixture("en-two-speakers.truth.json")).unwrap(),
        )
        .unwrap();
        let two = truth["segments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["text"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        let cases = [
            ("nl-fleurs-1784.wav", "groenland had nog weinig inwoners volgens noorse sagen werd erik de rode uit ijsland verbannen wegens moord vond groenland op weg naar het westen en gaf het zijn naam".to_string()),
            ("en-fleurs-1652.wav", "the major religion in moldova is orthodox christian".to_string()),
            ("en-two-speakers.wav", two),
        ];
        let configs: Vec<Pieces> = match std::env::var("PIECES") {
            // "min,pause,max;..." to compare settings
            Ok(v) => v
                .split(';')
                .map(|c| {
                    let p: Vec<f64> = c.split(',').map(|x| x.parse().unwrap()).collect();
                    Pieces {
                        min_s: p[0],
                        pause_ms: p[1] as usize,
                        max_s: p[2],
                    }
                })
                .collect(),
            Err(_) => vec![PIECES],
        };
        for pieces in configs {
            eprintln!("{pieces:?}");
            for (file, reference) in &cases {
                let audio = read_wav(&fixture(file));
                // Today: everything after the release.
                let t = Instant::now();
                let whole = tauri::async_runtime::block_on(engine.transcribe_chunk(&audio))
                    .unwrap()
                    .text;
                let whole_ms = t.elapsed().as_millis();
                // Pieces: fed as the mic does (20 ms blocks); only finish() is after the release.
                let (tx, rx) = std::sync::mpsc::channel();
                let worker = {
                    let engine = engine.clone();
                    std::thread::spawn(move || transcribe_pieces_with(pieces, engine, rx))
                };
                let started = Instant::now();
                for block in audio.chunks(engine::SAMPLE_RATE as usize / 50) {
                    tx.send(block.to_vec()).unwrap();
                }
                // Real time: the release comes when the speech is over.
                let speech =
                    Duration::from_secs_f64(audio.len() as f64 / engine::SAMPLE_RATE as f64);
                std::thread::sleep(speech.saturating_sub(started.elapsed()));
                let released = Instant::now();
                drop(tx);
                let text = worker.join().unwrap().unwrap();
                let after_ms = released.elapsed().as_millis();
                let (w_whole, w_pieces) = (wer(reference, &whole), wer(reference, &text));
                eprintln!(
                    "  {file}: {:.1} s; whole {whole_ms} ms after release, WER {w_whole:.3}; pieces {after_ms} ms after release, WER {w_pieces:.3}\n    whole:  {whole}\n    pieces: {text}",
                    speech.as_secs_f64()
                );
                if std::env::var("PIECES").is_err() {
                    assert!(w_pieces <= w_whole + 0.02, "{file}: pieces lose words");
                    assert!(after_ms < 700, "{file}: {after_ms} ms after the release");
                }
            }
        }
    }
}
