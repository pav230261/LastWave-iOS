//! iOS playback deck backed by AVFoundation's `AVPlayer`.
//!
//! libmpv cannot be loaded on iOS, so this implements the same [`MpvDeck`] contract the
//! playback service drives. mpv-only properties (filter graphs, demuxer sizes, ...) are
//! accepted and remembered but have no effect; gapless `loadfile ... append` is refused so
//! the service falls back to opening the next track normally.
//!
//! `AVPlayer` is main-thread-only. Commands are queued asynchronously on the main queue
//! (never blocking the caller, so no deadlock with a busy main thread); a poller thread
//! samples the player a few times per second and turns changes into [`DeckEvent`]s.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use dispatch2::{run_on_main, DispatchQueue, MainThreadBound};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::MainThreadMarker;
use objc2_av_foundation::{
    AVPlayer, AVPlayerActionAtItemEnd, AVPlayerItem, AVPlayerItemStatus, AVPlayerTimeControlStatus,
    AVURLAsset,
};
use objc2_core_media::CMTime;
use objc2_foundation::{NSDictionary, NSString, NSURL};
use tokio::sync::mpsc;

use super::playback_service::{DeckConfig, DeckEvent, DeckLog, DeckState, MpvDeck, MpvDeckFactory};

static NEXT_ID: AtomicU64 = AtomicU64::new(1_000_000);
static AUDIO_SESSION: Once = Once::new();

/// Puts the app's audio session in the `Playback` category so audio keeps playing with the
/// screen locked or the app in the background (needs `UIBackgroundModes: audio`).
pub fn activate_audio_session() {
    AUDIO_SESSION.call_once(|| unsafe {
        use objc2_avf_audio::{AVAudioSession, AVAudioSessionCategoryPlayback};
        let session = AVAudioSession::sharedInstance();
        if let Some(category) = AVAudioSessionCategoryPlayback {
            if let Err(err) = session.setCategory_error(category) {
                eprintln!("[avplayer] setCategory failed: {err:?}");
            }
        }
        if let Err(err) = session.setActive_error(true) {
            eprintln!("[avplayer] setActive failed: {err:?}");
        }
    });
}

#[derive(Default)]
pub struct AvPlayerDeckFactory;

impl MpvDeckFactory for AvPlayerDeckFactory {
    fn create(&self, config: DeckConfig) -> Result<Arc<dyn MpvDeck>, String> {
        Ok(Arc::new(AvPlayerDeck::create(config)?))
    }
}

type PlayerCell = Arc<MainThreadBound<Retained<AVPlayer>>>;

pub struct AvPlayerDeck {
    id: u64,
    role: &'static str,
    player: PlayerCell,
    state: Arc<Mutex<DeckState>>,
    props: Mutex<HashMap<String, String>>,
    /// True once the current item has played to its end (cleared by `open`).
    completed: Arc<AtomicBool>,
    /// Bumped by `open`/`stop` so the poller can tell items apart.
    generation: Arc<AtomicU64>,
    /// Generation of the item AVPlayer actually holds. Commands run asynchronously on the
    /// main queue, so for a moment after `open` the player still has the previous (often
    /// finished) item; events are ignored until this catches up with `generation`.
    loaded_generation: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<DeckEvent>,
    event_rx: Mutex<Option<mpsc::UnboundedReceiver<DeckEvent>>>,
}

fn secs(t: CMTime) -> Option<f64> {
    let s = unsafe { t.seconds() };
    (s.is_finite() && s >= 0.0).then_some(s)
}

impl AvPlayerDeck {
    pub fn create(config: DeckConfig) -> Result<Self, String> {
        activate_audio_session();
        let player: PlayerCell = run_on_main(|mtm| unsafe {
            let player = AVPlayer::new(mtm);
            player.setActionAtItemEnd(AVPlayerActionAtItemEnd::Pause);
            player.setAutomaticallyWaitsToMinimizeStalling(true);
            Arc::new(MainThreadBound::new(player, mtm))
        });
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let deck = Self {
            id: NEXT_ID.fetch_add(1, Ordering::SeqCst),
            role: config.role,
            player,
            state: Arc::new(Mutex::new(DeckState { volume: 100.0, rate: 1.0, ..Default::default() })),
            props: Mutex::new(HashMap::new()),
            completed: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(0)),
            loaded_generation: Arc::new(AtomicU64::new(0)),
            stop: Arc::new(AtomicBool::new(false)),
            event_tx,
            event_rx: Mutex::new(Some(event_rx)),
        };
        deck.spawn_poller();
        Ok(deck)
    }

    fn log(&self, text: String) {
        let _ = self.event_tx.send(DeckEvent::Log(DeckLog {
            prefix: format!("avplayer/{}", self.role),
            level: "info".into(),
            text,
        }));
    }

    /// Runs `f` on the main thread without waiting for it.
    fn on_main<F>(&self, f: F)
    where
        F: FnOnce(&AVPlayer, MainThreadMarker) + Send + 'static,
    {
        let player = Arc::clone(&self.player);
        if let Some(mtm) = MainThreadMarker::new() {
            f(player.get(mtm), mtm);
        } else {
            DispatchQueue::main().exec_async(move || {
                let mtm = unsafe { MainThreadMarker::new_unchecked() };
                f(player.get(mtm), mtm);
            });
        }
    }

    fn spawn_poller(&self) {
        let player = Arc::clone(&self.player);
        let state = Arc::clone(&self.state);
        let completed = Arc::clone(&self.completed);
        let generation = Arc::clone(&self.generation);
        let loaded_generation = Arc::clone(&self.loaded_generation);
        let stop = Arc::clone(&self.stop);
        let tx = self.event_tx.clone();
        std::thread::Builder::new()
            .name("avplayer-poll".into())
            .spawn(move || {
                let mut reported_error_gen = u64::MAX;
                while !stop.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(250));
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let player = Arc::clone(&player);
                    // (time_control, position, duration, item_status, error, has_item)
                    let sample = run_on_main(move |mtm| unsafe {
                        let p = player.get(mtm);
                        let tcs = p.timeControlStatus();
                        let pos = secs(p.currentTime());
                        match p.currentItem() {
                            Some(item) => {
                                let dur = secs(item.duration());
                                let status = item.status();
                                let err = item
                                    .error()
                                    .map(|e| e.localizedDescription().to_string());
                                (tcs, pos, dur, status, err, true)
                            }
                            None => (tcs, pos, None, AVPlayerItemStatus::Unknown, None, false),
                        }
                    });
                    let (tcs, pos, dur, status, err, has_item) = sample;
                    let gen = generation.load(Ordering::SeqCst);
                    if loaded_generation.load(Ordering::SeqCst) != gen {
                        // Sampled the previous item; its state means nothing for the new one.
                        continue;
                    }

                    if status == AVPlayerItemStatus::Failed && reported_error_gen != gen {
                        reported_error_gen = gen;
                        let msg = err.unwrap_or_else(|| "AVPlayer item failed".into());
                        let _ = tx.send(DeckEvent::Error(msg));
                        continue;
                    }

                    let playing = tcs != AVPlayerTimeControlStatus::Paused;
                    let buffering = tcs == AVPlayerTimeControlStatus::WaitingToPlayAtSpecifiedRate;
                    let mut st = match state.lock() {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    if st.playing != playing {
                        st.playing = playing;
                        let _ = tx.send(DeckEvent::Playing(playing));
                    }
                    if st.buffering != buffering {
                        st.buffering = buffering;
                        let _ = tx.send(DeckEvent::Buffering(buffering));
                    }
                    if let Some(d) = dur {
                        let d = Duration::from_secs_f64(d);
                        if d != st.duration {
                            st.duration = d;
                            let _ = tx.send(DeckEvent::DurationChanged(d));
                        }
                    }
                    if let Some(p) = pos {
                        let p = Duration::from_secs_f64(p);
                        if p != st.position {
                            st.position = p;
                            let _ = tx.send(DeckEvent::Position(p));
                        }
                    }
                    // End of item: AVPlayer pauses itself at the end (actionAtItemEnd = Pause).
                    if has_item
                        && !playing
                        && st.duration > Duration::ZERO
                        && st.position + Duration::from_millis(400) >= st.duration
                        && !completed.swap(true, Ordering::SeqCst)
                    {
                        drop(st);
                        let _ = tx.send(DeckEvent::Completed);
                    }
                }
            })
            .map(|_| ())
            .unwrap_or_else(|e| eprintln!("[avplayer] poller spawn failed: {e}"));
    }

    fn apply_pause(&self, paused: bool) {
        let rate = self.state.lock().map(|s| s.rate).unwrap_or(1.0) as f32;
        self.on_main(move |p, _| unsafe {
            if paused {
                p.pause();
            } else {
                p.playImmediatelyAtRate(rate);
            }
        });
    }
}

impl MpvDeck for AvPlayerDeck {
    fn id(&self) -> u64 {
        self.id
    }

    fn state(&self) -> DeckState {
        self.state.lock().map(|s| *s).unwrap_or_default()
    }

    fn set_property(&self, name: &str, value: &str) -> Result<(), String> {
        if let Ok(mut props) = self.props.lock() {
            props.insert(name.to_string(), value.to_string());
        }
        match name {
            "pause" => self.apply_pause(value == "yes"),
            "mute" => {
                let muted = value == "yes";
                self.on_main(move |p, _| unsafe { p.setMuted(muted) });
            }
            "volume" => {
                if let Ok(v) = value.parse::<f64>() {
                    return self.set_volume(v);
                }
            }
            "speed" => {
                if let Ok(r) = value.parse::<f64>() {
                    return self.set_rate(r);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn get_property(&self, name: &str) -> Option<String> {
        let st = self.state();
        match name {
            "time-pos" | "playback-time" => Some(format!("{:.3}", st.position.as_secs_f64())),
            "duration" => Some(format!("{:.3}", st.duration.as_secs_f64())),
            "pause" => Some(if st.playing { "no" } else { "yes" }.into()),
            "volume" => Some(format!("{:.2}", st.volume)),
            "speed" => Some(format!("{:.6}", st.rate)),
            "eof-reached" => Some(if self.completed.load(Ordering::SeqCst) { "yes" } else { "no" }.into()),
            _ => self.props.lock().ok()?.get(name).cloned(),
        }
    }

    fn command(&self, args: &[&str]) -> Result<(), String> {
        match args {
            ["loadfile", url, "replace", ..] => self.open(url, &HashMap::new(), None, true),
            ["stop", ..] => self.stop(),
            ["cycle", "pause", ..] => self.play_or_pause(),
            ["seek", pos, rest @ ..] => {
                let v: f64 = pos.parse().map_err(|_| format!("bad seek target {pos}"))?;
                let target = if rest.first().is_some_and(|m| m.starts_with("absolute")) {
                    v
                } else {
                    self.state().position.as_secs_f64() + v
                };
                self.seek(Duration::from_secs_f64(target.max(0.0)))
            }
            // Gapless queueing (and anything else mpv-specific) is not supported here;
            // the service falls back to a normal open when this fails.
            ["loadfile", ..] | ["playlist-clear", ..] | ["playlist-remove", ..] => {
                Err(format!("{} unsupported on AVPlayer", args[0]))
            }
            _ => Ok(()),
        }
    }

    fn open(
        &self,
        url: &str,
        headers: &HashMap<String, String>,
        start: Option<Duration>,
        play: bool,
    ) -> Result<(), String> {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.completed.store(false, Ordering::SeqCst);
        if let Ok(mut st) = self.state.lock() {
            st.position = start.unwrap_or_default();
            st.duration = Duration::ZERO;
            st.buffered = Duration::ZERO;
        }
        let url = url.to_string();
        let headers = headers.clone();
        let rate = self.state().rate as f32;
        self.log(format!("open gen={gen} play={play} start={start:?}"));
        let tx = self.event_tx.clone();
        let loaded_generation = Arc::clone(&self.loaded_generation);
        self.on_main(move |p, mtm| unsafe {
            let nsurl = if url.starts_with('/') {
                Some(NSURL::fileURLWithPath(&NSString::from_str(&url)))
            } else {
                NSURL::URLWithString(&NSString::from_str(&url))
            };
            let Some(nsurl) = nsurl else {
                p.replaceCurrentItemWithPlayerItem(None);
                loaded_generation.store(gen, Ordering::SeqCst);
                let _ = tx.send(DeckEvent::Error(format!("invalid URL: {url}")));
                return;
            };
            let options: Option<Retained<NSDictionary<NSString, AnyObject>>> = if headers.is_empty() {
                None
            } else {
                let keys: Vec<Retained<NSString>> = headers.keys().map(|k| NSString::from_str(k)).collect();
                let vals: Vec<Retained<NSString>> = headers.values().map(|v| NSString::from_str(v)).collect();
                let key_refs: Vec<&NSString> = keys.iter().map(|k| &**k).collect();
                let val_refs: Vec<&NSString> = vals.iter().map(|v| &**v).collect();
                let header_dict = NSDictionary::from_slices(&key_refs, &val_refs);
                // Undocumented but long-standing AVURLAsset option for custom request headers.
                let opt_key = NSString::from_str("AVURLAssetHTTPHeaderFieldsKey");
                let header_obj: Retained<AnyObject> = Retained::into_super(Retained::into_super(header_dict));
                Some(NSDictionary::from_slices(&[&*opt_key], &[&*header_obj]))
            };
            let asset = AVURLAsset::URLAssetWithURL_options(&nsurl, options.as_deref());
            let item = AVPlayerItem::playerItemWithAsset(&asset, mtm);
            p.replaceCurrentItemWithPlayerItem(Some(&item));
            loaded_generation.store(gen, Ordering::SeqCst);
            if let Some(s) = start {
                p.seekToTime(CMTime::with_seconds(s.as_secs_f64(), 1000));
            }
            if play {
                p.playImmediatelyAtRate(rate);
            } else {
                p.pause();
            }
        });
        Ok(())
    }

    fn play(&self) -> Result<(), String> {
        self.apply_pause(false);
        Ok(())
    }

    fn pause(&self) -> Result<(), String> {
        self.apply_pause(true);
        Ok(())
    }

    fn play_or_pause(&self) -> Result<(), String> {
        let playing = self.state().playing;
        self.apply_pause(playing);
        Ok(())
    }

    fn stop(&self) -> Result<(), String> {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let loaded_generation = Arc::clone(&self.loaded_generation);
        self.on_main(move |p, _| unsafe {
            p.pause();
            p.replaceCurrentItemWithPlayerItem(None);
            loaded_generation.store(gen, Ordering::SeqCst);
        });
        if let Ok(mut st) = self.state.lock() {
            st.position = Duration::ZERO;
            st.duration = Duration::ZERO;
        }
        Ok(())
    }

    fn seek(&self, position: Duration) -> Result<(), String> {
        if let Ok(mut st) = self.state.lock() {
            st.position = position;
        }
        self.completed.store(false, Ordering::SeqCst);
        self.on_main(move |p, _| unsafe {
            p.seekToTime(CMTime::with_seconds(position.as_secs_f64(), 1000));
        });
        Ok(())
    }

    fn set_volume(&self, volume: f64) -> Result<(), String> {
        let clamped = volume.clamp(0.0, 100.0);
        if let Ok(mut st) = self.state.lock() {
            st.volume = clamped;
        }
        let v = (clamped / 100.0) as f32;
        self.on_main(move |p, _| unsafe { p.setVolume(v) });
        Ok(())
    }

    fn set_rate(&self, rate: f64) -> Result<(), String> {
        let rate = rate.clamp(0.25, 4.0);
        let playing = {
            let mut st = self.state.lock().map_err(|e| e.to_string())?;
            st.rate = rate;
            st.playing
        };
        let r = rate as f32;
        self.on_main(move |p, _| unsafe {
            p.setDefaultRate(r);
            if playing {
                p.setRate(r);
            }
        });
        Ok(())
    }

    fn set_audio_device(&self, _device: &str) -> Result<(), String> {
        // iOS routes audio itself (speaker, AirPods, AirPlay); nothing to pick here.
        Ok(())
    }

    fn subscribe_events(&self) -> Option<mpsc::UnboundedReceiver<DeckEvent>> {
        self.event_rx.lock().ok()?.take()
    }

    fn dispose(&self) {
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.stop();
    }
}

impl Drop for AvPlayerDeck {
    fn drop(&mut self) {
        self.dispose();
    }
}
