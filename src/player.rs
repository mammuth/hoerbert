//! The player actor: owns queue, history and the current track, runs the
//! 20 ms audio tick (PCM → gain → Opus) and publishes state snapshots.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use audiopus::coder::Encoder;
use audiopus::{Application, Bitrate, Channels, SampleRate};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};
use tsclientlib::MessageTarget;
use uuid::Uuid;

use crate::audio::{Decoder, Frame, Pull, FRAME_LEN};
use crate::config::Config;
use crate::model::*;
use crate::resolver::{Resolver, StreamInfo};
use crate::soundboard::Sound;
use crate::sponsorblock;
use crate::store::{Persisted, Store};
use crate::ts::{AudioOut, TsCmd};
use crate::tts::Speech;

const HISTORY_MAX: usize = 50;
const EVENTS_MAX: usize = 100;
/// Stop instead of skipping after this many unresolvable tracks in a row.
const MAX_RESOLVE_FAILURES: u32 = 3;
/// Ticks later than this count as late (risk of audible jitter).
const LATE_TICK: Duration = Duration::from_millis(10);
const PREBUFFER_FRAMES: usize = 25; // 0.5 s before we start talking
const STREAM_CACHE_TTL: Duration = Duration::from_secs(45 * 60);
const MAX_RETRIES: u8 = 2;
/// Pause once nobody has been listening in our channel for this long.
const EMPTY_CHANNEL_GRACE: Duration = Duration::from_secs(60);
/// Speech messages waiting beyond this are dropped.
const SPEECH_QUEUE_MAX: usize = 5;
/// Music gain change per 20 ms frame while ducking (~0.2 s fade) and
/// unducking (~0.4 s fade).
const DUCK_DOWN: f32 = 0.1;
const DUCK_UP: f32 = 0.05;

pub enum Cmd {
	Add { tracks: Vec<Track>, requested_by: Option<String>, next: bool, play_now: bool },
	Skip,
	Prev,
	Pause,
	Resume,
	Toggle,
	Stop,
	Seek(f64),
	Remove(Uuid),
	Move { id: Uuid, to: usize },
	PlayItem(Uuid),
	Clear,
	TsStatus(TsStatus),
	/// Soundboard clip, mixed over the music.
	PlaySound(Sound),
	/// Text to speech; queued, the music ducks while it talks.
	Say(Speech),
}

#[derive(Clone)]
pub struct PlayerHandle {
	cmd_tx: mpsc::Sender<(Cmd, Option<String>)>,
	state_rx: watch::Receiver<Arc<StateSnapshot>>,
}

impl PlayerHandle {
	pub async fn send(&self, cmd: Cmd) { self.send_as(cmd, None).await }

	/// `by`: who triggered the command, for the history's event log.
	pub async fn send_as(&self, cmd: Cmd, by: Option<String>) {
		if self.cmd_tx.send((cmd, by)).await.is_err() {
			error!("player actor is gone");
		}
	}
	pub fn snapshot(&self) -> Arc<StateSnapshot> { self.state_rx.borrow().clone() }
	pub fn subscribe(&self) -> watch::Receiver<Arc<StateSnapshot>> { self.state_rx.clone() }
}

struct LoadResult {
	gen: u64,
	/// Track the result belongs to (prefetches are cached under it).
	url: String,
	result: Result<(StreamInfo, Vec<Segment>)>,
}

struct Current {
	item: QueueItem,
	gen: u64,
	status: PlaybackStatus,
	decoder: Option<Decoder>,
	stream: Option<StreamInfo>,
	segments: Vec<Segment>,
	/// Position where the current decoder started (after seek/resume).
	base_pos: f64,
	frames_played: u64,
	prebuffered: bool,
	starved_ticks: u32,
	retries: u8,
	pipe_fallback: bool,
	talking: bool,
	stats: PlayStats,
}

/// Per-track playback health, logged when the track ends.
#[derive(Default)]
struct PlayStats {
	/// Frames sent, across seeks and retries (unlike `frames_played`).
	frames: u64,
	/// Frames the TeamSpeak thread could not take (silently lost audio).
	dropped: u32,
	/// Decoder underruns after prebuffering, and their total length.
	stalls: u32,
	stall_ticks: u32,
	/// Ticks that fired more than LATE_TICK late.
	late_ticks: u32,
	max_late_ms: u64,
}

impl Current {
	fn position(&self) -> f64 { self.base_pos + self.frames_played as f64 * 0.02 }
	fn duration(&self) -> Option<f64> {
		self.stream.as_ref().and_then(|s| s.duration).or(self.item.track.duration)
	}
}

pub struct Player {
	cfg: Config,
	store: Store,
	resolver: Resolver,
	http: reqwest::Client,
	queue: Vec<QueueItem>,
	history: Vec<QueueItem>,
	/// Newest first.
	events: Vec<Event>,
	current: Option<Current>,
	/// Soundboard clip currently playing.
	sfx: Option<Decoder>,
	/// Gain of `sfx`, independent of the music volume.
	sfx_gain: f32,
	/// Speech currently talking, and the messages waiting after it.
	speech: Option<Decoder>,
	/// The speech talking now is a greeting (ducks deeper).
	greeting: bool,
	speeches: VecDeque<(Speech, Option<String>)>,
	/// Current music gain, faded towards `tts_duck` while speech talks.
	duck: f32,
	volume: f32,
	ts_status: TsStatus,
	last_error: Option<String>,
	/// Consecutive tracks whose stream could not be resolved.
	resolve_failures: u32,
	/// Since when nobody is listening in our channel (`None`: someone is).
	empty_since: Option<Instant>,
	/// Paused because the channel emptied; resumes once someone listens again.
	auto_paused: bool,
	version: u64,
	gen_counter: u64,
	state_tx: watch::Sender<Arc<StateSnapshot>>,
	audio_tx: mpsc::Sender<AudioOut>,
	ts_tx: mpsc::Sender<TsCmd>,
	encoder: Encoder,
	opus_buf: Vec<u8>,
	load_tx: mpsc::Sender<LoadResult>,
	stream_cache: HashMap<String, (Instant, StreamInfo)>,
	/// URL of the prefetch currently in flight.
	prefetching: Option<String>,
	dirty: bool,
	last_save: Instant,
	last_publish: Instant,
}

pub fn spawn(
	cfg: Config,
	store: Store,
	resolver: Resolver,
	audio_tx: mpsc::Sender<AudioOut>,
	ts_tx: mpsc::Sender<TsCmd>,
) -> Result<PlayerHandle> {
	let persisted = store.load();
	let mut encoder = Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)?;
	encoder.set_bitrate(Bitrate::BitsPerSecond(cfg.opus_bitrate))?;
	// Some loss on the uplink is expected; trade a little bitrate for robustness.
	encoder.set_inband_fec(true)?;
	encoder.set_packet_loss_perc(5)?;
	let ts_status = TsStatus { connected: false, server: cfg.ts_address.clone(), channel: None, listeners: 0, users: Vec::new(), channels: Vec::new(), error: None };
	let (cmd_tx, cmd_rx) = mpsc::channel(64);
	let (load_tx, load_rx) = mpsc::channel(8);
	let mut player = Player {
		volume: cfg.music_volume,
		queue: persisted.queue,
		history: persisted.history,
		events: persisted.events,
		cfg,
		store,
		resolver,
		http: reqwest::Client::builder().user_agent("hoerbert/0.1").build()?,
		current: None,
		sfx: None,
		sfx_gain: 1.0,
		speech: None,
		greeting: false,
		speeches: VecDeque::new(),
		duck: 1.0,
		ts_status,
		last_error: None,
		resolve_failures: 0,
		empty_since: Some(Instant::now()),
		auto_paused: false,
		version: 0,
		gen_counter: 0,
		state_tx: watch::channel(Arc::new(empty_snapshot())).0,
		audio_tx,
		ts_tx,
		encoder,
		opus_buf: vec![0u8; 4000],
		load_tx,
		stream_cache: HashMap::new(),
		prefetching: None,
		dirty: false,
		last_save: Instant::now(),
		last_publish: Instant::now(),
	};
	player.prune_history();
	let (state_tx, state_rx) = watch::channel(Arc::new(player.snapshot()));
	player.state_tx = state_tx;
	tokio::spawn(async move { player.run(cmd_rx, load_rx).await });
	Ok(PlayerHandle { cmd_tx, state_rx })
}

fn empty_snapshot() -> StateSnapshot {
	StateSnapshot {
		version: 0,
		ts: TsStatus { connected: false, server: String::new(), channel: None, listeners: 0, users: Vec::new(), channels: Vec::new(), error: None },
		playback: Playback {
			status: PlaybackStatus::Idle,
			item: None,
			position: 0.0,
			position_at: now_ms(),
			segments: vec![],
			error: None,
		},
		queue: vec![],
		history: vec![],
		events: vec![],
	}
}

impl Player {
	async fn run(mut self, mut cmd_rx: mpsc::Receiver<(Cmd, Option<String>)>, mut load_rx: mpsc::Receiver<LoadResult>) {
		let mut tick = tokio::time::interval(Duration::from_millis(20));
		tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
		// Start idle: the restored queue waits for an explicit play.
		self.publish();
		let mut ticking = false;
		loop {
			// Idle/paused/loading: no tick, so the actor sleeps until a command.
			let needs_tick = self.needs_tick();
			if needs_tick && !ticking {
				// Burst would otherwise replay every tick missed while idle.
				tick.reset();
			}
			ticking = needs_tick;
			tokio::select! {
				t = tick.tick(), if needs_tick => self.on_tick(t.elapsed()).await,
				Some((cmd, by)) = cmd_rx.recv() => {
					self.handle(cmd, by).await;
					// The queue head may have changed (request added, moved…).
					if self.current.is_some() {
						self.prefetch_next();
					}
					self.publish();
				}
				Some(res) = load_rx.recv() => {
					self.on_loaded(res).await;
					self.publish();
				}
			}
			// Without ticks no later iteration may come to flush a debounced save.
			if self.dirty && (!needs_tick || self.last_save.elapsed() > Duration::from_secs(1)) {
				self.save();
			}
		}
	}

	/// Only playing music, a soundboard clip or speech needs the 20 ms audio tick.
	fn needs_tick(&self) -> bool {
		self.sfx.is_some() || self.speech.is_some() || self.current.as_ref().is_some_and(|c| c.status == PlaybackStatus::Playing)
	}

	fn save(&mut self) {
		let data = Persisted {
			queue: self.queue.clone(),
			history: self.history.clone(),
			events: self.events.clone(),
		};
		if let Err(e) = self.store.save(&data) {
			error!(error = %e, "failed to persist state");
		}
		self.dirty = false;
		self.last_save = Instant::now();
	}

	fn snapshot(&self) -> StateSnapshot {
		let playback = match &self.current {
			Some(c) => Playback {
				status: c.status,
				item: Some(c.item.clone()),
				position: c.position(),
				position_at: now_ms(),
				segments: c.segments.clone(),
				error: self.last_error.clone(),
			},
			None => Playback {
				status: PlaybackStatus::Idle,
				item: None,
				position: 0.0,
				position_at: now_ms(),
				segments: vec![],
				error: self.last_error.clone(),
			},
		};
		StateSnapshot {
			version: self.version,
			ts: self.ts_status.clone(),
			playback,
			queue: self.queue.clone(),
			history: self.history.clone(),
			events: self.events.clone(),
		}
	}

	fn publish(&mut self) {
		self.version += 1;
		let snap = Arc::new(self.snapshot());
		let _ = self.state_tx.send(snap);
		self.last_publish = Instant::now();
	}

	// ---------------------------------------------------------------- commands

	fn log(&mut self, by: Option<String>, kind: EventKind) {
		self.events.insert(0, Event::new(by, kind));
		self.events.truncate(EVENTS_MAX);
		self.prune_history();
		self.dirty = true;
	}

	/// Forget tracks and events older than `history_hours`.
	fn prune_history(&mut self) {
		let cutoff = now_ms().saturating_sub(self.cfg.history_hours * 3600 * 1000);
		self.history.retain(|i| i.played_at.unwrap_or(i.added_at) >= cutoff);
		self.events.retain(|e| e.at >= cutoff);
	}

	async fn handle(&mut self, cmd: Cmd, by: Option<String>) {
		// Someone is using the bot: give them a fresh grace period before auto-pause.
		if !matches!(cmd, Cmd::TsStatus(_)) && self.empty_since.is_some() {
			self.empty_since = Some(Instant::now());
		}
		match cmd {
			Cmd::Add { tracks, requested_by, next, play_now } => {
				// A single track is a request; playlists/mixes are background
				// music that only plays once all requests are done.
				let request = tracks.len() == 1;
				let items: Vec<QueueItem> =
					tracks.into_iter().map(|t| QueueItem { request, ..QueueItem::new(t, requested_by.clone()) }).collect();
				if items.is_empty() {
					return;
				}
				if next || play_now {
					let mut rest = std::mem::take(&mut self.queue);
					self.queue = items;
					self.queue.append(&mut rest);
				} else if request {
					let at = self.queue.iter().position(|i| !i.request).unwrap_or(self.queue.len());
					self.queue.splice(at..at, items);
				} else {
					self.queue.extend(items);
				}
				self.dirty = true;
				if play_now && self.current.is_some() {
					self.finish_current().await;
					self.start_next().await;
				} else if self.current.is_none() {
					self.start_next().await;
				} else if resume_on_add(self.current.as_ref().map(|c| c.status), self.auto_paused) {
					// Adding music means "play": undo a manual pause.
					self.log(requested_by, EventKind::Resume);
					self.set_paused(false);
				}
			}
			Cmd::Skip => {
				if let Some(c) = &self.current {
					let (title, requested_by) = (c.item.track.title.clone(), c.item.requested_by.clone());
					self.log(by, EventKind::Skip { title, requested_by });
				}
				self.finish_current().await;
				self.start_next().await;
			}
			Cmd::Prev => {
				if let Some(prev) = (!self.history.is_empty()).then(|| self.history.remove(0)) {
					self.log(by, EventKind::Prev { title: prev.track.title.clone() });
					if let Some(c) = self.current.take() {
						if let Some(d) = c.decoder {
							d.kill().await;
						}
						self.queue.insert(0, c.item);
					}
					self.queue.insert(0, prev);
					self.dirty = true;
					self.start_next().await;
				} else {
					self.seek(0.0);
				}
			}
			Cmd::Pause | Cmd::Resume | Cmd::Toggle => {
				let status = self.current.as_ref().map(|c| c.status);
				let pause = match cmd {
					Cmd::Pause => true,
					Cmd::Resume => false,
					_ => status.is_some_and(|s| s != PlaybackStatus::Paused),
				};
				match status {
					None if !pause => {
						if !self.queue.is_empty() {
							self.log(by, EventKind::Resume);
						}
						self.start_next().await;
					}
					None => {}
					Some(s) => {
						if pause && s == PlaybackStatus::Playing {
							self.log(by, EventKind::Pause);
						} else if !pause && s == PlaybackStatus::Paused {
							self.log(by, EventKind::Resume);
						}
						self.set_paused(pause);
					}
				}
			}
			Cmd::Stop => {
				if self.current.is_some() {
					self.log(by, EventKind::Stop);
				}
				self.stop().await;
			}
			Cmd::Seek(pos) => self.seek(pos),
			Cmd::Remove(id) => {
				if let Some(idx) = self.queue.iter().position(|i| i.id == id) {
					let item = self.queue.remove(idx);
					self.log(by, EventKind::Remove { title: item.track.title });
				}
			}
			Cmd::Move { id, to } => {
				if let Some(from) = self.queue.iter().position(|i| i.id == id) {
					let item = self.queue.remove(from);
					let to = to.min(self.queue.len());
					self.queue.insert(to, item);
					self.dirty = true;
				}
			}
			Cmd::PlayItem(id) => {
				if let Some(idx) = self.queue.iter().position(|i| i.id == id) {
					let item = self.queue.remove(idx);
					self.queue.insert(0, item);
					self.finish_current().await;
					self.start_next().await;
				}
			}
			Cmd::Clear => {
				if !self.queue.is_empty() {
					self.log(by, EventKind::Clear { count: self.queue.len() });
				}
				self.queue.clear();
				self.dirty = true;
			}
			Cmd::PlaySound(sound) => {
				// A new clip replaces the one still playing.
				if let Some(d) = self.sfx.take() {
					tokio::spawn(d.kill());
				}
				let stream = StreamInfo { url: sound.url, headers: HashMap::new(), is_live: false, duration: None, direct: true, available_at: None };
				match Decoder::spawn_url(&self.cfg, &stream, 0.0) {
					Ok(d) => {
						self.sfx = Some(d);
						self.sfx_gain = self.cfg.soundboard_volume * sound.volume;
						self.log(by, EventKind::Sound { name: sound.name, emoji: sound.emoji });
					}
					Err(e) => warn!(error = %e, url = %stream.url, "could not start sound"),
				}
			}
			Cmd::Say(speech) => {
				if self.speeches.len() >= SPEECH_QUEUE_MAX {
					warn!(text = %speech.text, "speech queue full, dropping message");
					return;
				}
				self.speeches.push_back((speech, by));
				if self.speech.is_none() {
					self.start_speech();
				}
			}
			Cmd::TsStatus(s) => {
				let listening = s.listeners > 0;
				// Moved to another channel; a fresh (re)connect has no previous channel.
				let moved = self.ts_status.channel.is_some() && s.channel.is_some() && self.ts_status.channel != s.channel;
				self.ts_status = s;
				if !listening {
					self.empty_since.get_or_insert_with(Instant::now);
				} else {
					self.empty_since = None;
					let paused = self.current.as_ref().is_some_and(|c| c.status == PlaybackStatus::Paused);
					if moved && self.current.is_none() && !self.queue.is_empty() {
						info!("moved to listeners, starting queue");
						self.log(None, EventKind::AutoResume);
						self.start_next().await;
						if let Some(c) = &self.current {
							self.announce(format!("Starting the queue: {} (type {}help to control me)", c.item.track.title, self.cfg.command_prefix));
						}
					} else if self.auto_paused || (moved && paused) {
						info!(moved, "listeners are here, resuming");
						self.set_paused(false);
						self.log(None, EventKind::AutoResume);
						if let Some(c) = &self.current {
							self.announce(format!("Resuming: {} (type {}help to control me)", c.item.track.title, self.cfg.command_prefix));
						}
					}
				}
			}
		}
	}

	fn set_paused(&mut self, paused: bool) {
		self.auto_paused = false;
		let mut reload = None;
		if let Some(c) = &mut self.current {
			if paused && c.status == PlaybackStatus::Playing {
				c.status = PlaybackStatus::Paused;
				if c.talking {
					let _ = self.audio_tx.try_send(AudioOut::End);
					c.talking = false;
				}
			} else if !paused && c.status == PlaybackStatus::Paused {
				if c.decoder.is_some() {
					c.status = PlaybackStatus::Playing;
				} else {
					// Auto-pause dropped the decoder: re-resolve (the URL may have
					// expired meanwhile) and continue from `base_pos`.
					c.status = PlaybackStatus::Loading;
					reload = Some((c.gen, c.item.track.clone()));
				}
			}
		}
		if let Some((gen, track)) = reload {
			self.spawn_load(gen, track, 0.0);
		}
	}

	/// Post to our current channel's chat.
	fn announce(&self, text: String) {
		let _ = self.ts_tx.try_send(TsCmd::SendMessage { target: MessageTarget::Channel, text });
	}

	/// Show a playback error in the web UI and the channel chat, so listeners
	/// see why nothing plays (e.g. YouTube's bot check).
	fn report_error(&mut self, msg: String) {
		self.announce(format!("⚠ {msg}"));
		self.last_error = Some(msg);
	}

	/// Nobody is listening: pause and free the stream so we don't keep
	/// streaming into an empty channel. Resumes once listeners are back.
	async fn auto_pause(&mut self) {
		let Some(c) = &mut self.current else { return };
		info!(title = %c.item.track.title, "channel empty, pausing");
		let msg = format!("Nobody listening, pausing: {}", c.item.track.title);
		c.base_pos = c.position();
		c.frames_played = 0;
		c.prebuffered = false;
		c.starved_ticks = 0;
		let decoder = c.decoder.take();
		self.set_paused(true);
		self.auto_paused = true;
		self.log(None, EventKind::AutoPause);
		self.announce(msg);
		if let Some(d) = decoder {
			d.kill().await;
		}
	}

	fn seek(&mut self, pos: f64) {
		let cfg = self.cfg.clone();
		let Some(c) = &mut self.current else { return };
		let Some(stream) = c.stream.clone() else { return };
		if stream.is_live {
			return;
		}
		let pos = pos.max(0.0);
		if let Some(d) = c.duration() {
			if pos >= d - 0.5 {
				// Seeking past the end == finishing the track; handled on next tick.
				if let Some(dec) = c.decoder.take() {
					tokio::spawn(dec.kill());
				}
				c.base_pos = d;
				c.frames_played = 0;
				c.prebuffered = true;
				return;
			}
		}
		if let Some(dec) = c.decoder.take() {
			tokio::spawn(dec.kill());
		}
		c.base_pos = pos;
		c.frames_played = 0;
		c.prebuffered = false;
		c.starved_ticks = 0;
		match if c.pipe_fallback {
			Decoder::spawn_pipe(&cfg, &c.item.track.url, pos)
		} else {
			Decoder::spawn_url(&cfg, &stream, pos)
		} {
			Ok(dec) => c.decoder = Some(dec),
			Err(e) => {
				error!(error = %e, "seek failed to restart decoder");
				self.report_error(format!("{e:#}"));
			}
		}
	}

	// ------------------------------------------------------------- lifecycle

	/// Pop the next item off the queue and begin loading it.
	async fn start_next(&mut self) {
		if self.queue.is_empty() {
			let _ = self.audio_tx.try_send(AudioOut::End);
			return;
		}
		let mut item = self.queue.remove(0);
		item.played_at = Some(now_ms());
		self.dirty = true;
		self.gen_counter += 1;
		let gen = self.gen_counter;
		info!(title = %item.track.title, url = %item.track.url, "loading track");
		self.current = Some(Current {
			item: item.clone(),
			gen,
			status: PlaybackStatus::Loading,
			decoder: None,
			stream: None,
			segments: vec![],
			base_pos: 0.0,
			frames_played: 0,
			prebuffered: false,
			starved_ticks: 0,
			retries: 0,
			stats: PlayStats::default(),
			pipe_fallback: false,
			talking: false,
		});
		self.last_error = None;
		self.spawn_load(gen, item.track, 0.0);
	}

	fn cached_stream(&mut self, url: &str) -> Option<StreamInfo> {
		self.stream_cache.retain(|_, (t, _)| t.elapsed() < STREAM_CACHE_TTL);
		self.stream_cache.get(url).map(|(_, s)| s.clone())
	}

	fn spawn_load(&mut self, gen: u64, track: Track, _start: f64) {
		let cached = self.cached_stream(&track.url);
		let resolver = self.resolver.clone();
		let http = self.http.clone();
		let tx = self.load_tx.clone();
		let sb_on = self.cfg.sponsorblock;
		let cats = self.cfg.sponsorblock_categories.clone();
		tokio::spawn(async move {
			let stream_fut = async {
				match cached {
					Some(s) => Ok(s),
					None => resolver.stream_info(&track).await,
				}
			};
			let sb_fut = async {
				let is_yt = track.source.as_deref().map(|s| s.starts_with("youtube")).unwrap_or(false);
				match (&track.source_id, sb_on && is_yt) {
					(Some(id), true) => sponsorblock::fetch_segments(&http, id, &cats).await.unwrap_or_else(|e| {
						warn!(error = %e, "sponsorblock lookup failed");
						vec![]
					}),
					_ => vec![],
				}
			};
			let (stream, segments) = tokio::join!(stream_fut, sb_fut);
			if let Ok(s) = &stream {
				s.wait_until_available().await;
			}
			let _ = tx.send(LoadResult { gen, url: track.url, result: stream.map(|s| (s, segments)) }).await;
		});
	}

	/// Pre-resolve the next queued track so the gap between songs is short.
	fn prefetch_next(&mut self) {
		let Some(next) = self.queue.first() else { return };
		let track = next.track.clone();
		if self.cached_stream(&track.url).is_some()
			|| track.source.as_deref() == Some("direct")
			|| self.prefetching.as_deref() == Some(track.url.as_str())
		{
			return;
		}
		self.prefetching = Some(track.url.clone());
		let resolver = self.resolver.clone();
		let tx = self.load_tx.clone();
		tokio::spawn(async move {
			// gen 0 == prefetch result, never matches a live load
			let result = resolver.stream_info(&track).await.map(|s| (s, vec![]));
			let _ = tx.send(LoadResult { gen: 0, url: track.url, result }).await;
		});
	}

	async fn on_loaded(&mut self, res: LoadResult) {
		if res.gen == 0 {
			if self.prefetching.as_deref() == Some(res.url.as_str()) {
				self.prefetching = None;
			}
			if let Ok((s, _)) = res.result {
				if self.cached_stream(&res.url).is_none() {
					self.stream_cache.insert(res.url, (Instant::now(), s));
				}
			}
			return;
		}
		let cfg = self.cfg.clone();
		let Some(c) = &mut self.current else { return };
		if c.gen != res.gen {
			return; // stale (user skipped while loading)
		}
		match res.result {
			Ok((stream, segments)) => {
				self.stream_cache.insert(c.item.track.url.clone(), (Instant::now(), stream.clone()));
				if c.item.track.duration.is_none() && stream.duration.is_some() {
					c.item.track.duration = stream.duration;
				}
				c.segments = segments;
				match Decoder::spawn_url(&cfg, &stream, c.base_pos) {
					Ok(dec) => {
						c.decoder = Some(dec);
						c.stream = Some(stream);
						c.status = PlaybackStatus::Playing;
						c.prebuffered = false;
						info!(title = %c.item.track.title, segments = c.segments.len(), "playing");
						self.resolve_failures = 0;
						self.prefetch_next();
					}
					Err(e) => {
						error!(error = %e, "ffmpeg spawn failed");
						self.report_error(format!("{e:#}"));
						self.finish_current().await;
						self.start_next().await;
					}
				}
			}
			Err(e) => {
				let title = c.item.track.title.clone();
				self.report_error(format!("{title}: {e:#}"));
				let msg = format!("{e:#}");
				// Errors specific to this one video say nothing about the
				// resolver's health, so they must not trip the stop below.
				if !is_track_unavailable(&msg) {
					self.resolve_failures += 1;
				}
				// A bot check / login wall hits every track: skipping would just
				// drain the queue. Stop and keep the track instead.
				if (msg.contains("Sign in to confirm you") && msg.contains("bot")) || self.resolve_failures >= MAX_RESOLVE_FAILURES {
					error!(error = %e, failures = self.resolve_failures, "resolving keeps failing, stopping playback");
					self.resolve_failures = 0;
					self.stop().await;
				} else {
					warn!(error = %e, title = %title, "could not resolve stream, skipping");
					self.finish_current().await;
					self.start_next().await;
				}
			}
		}
	}

	/// Stop playback and put the current item back at the front of the queue.
	async fn stop(&mut self) {
		if let Some(c) = self.current.take() {
			if let Some(d) = c.decoder {
				d.kill().await;
			}
			self.queue.insert(0, c.item);
			self.dirty = true;
		}
		let _ = self.audio_tx.try_send(AudioOut::End);
	}

	/// Move the current item to history.
	async fn finish_current(&mut self) {
		let Some(c) = self.current.take() else { return };
		let s = &c.stats;
		info!(
			title = %c.item.track.title,
			frames = s.frames,
			dropped = s.dropped,
			stalls = s.stalls,
			stall_ms = s.stall_ticks * 20,
			late_ticks = s.late_ticks,
			max_late_ms = s.max_late_ms,
			"track stats"
		);
		if let Some(d) = c.decoder {
			d.kill().await;
		}
		if c.talking {
			let _ = self.audio_tx.try_send(AudioOut::End);
		}
		self.history.insert(0, c.item);
		self.history.truncate(HISTORY_MAX);
		self.prune_history();
		self.dirty = true;
	}

	// ------------------------------------------------------------------ tick

	/// `late`: how far behind schedule this tick fired.
	async fn on_tick(&mut self, late: Duration) {
		let mut finished = false;
		let mut retry: Option<(f64, bool)> = None; // (position, use_pipe)
		let mut skip_to: Option<f64> = None;
		let mut publish = false;
		let mut music: Option<Frame> = None;
		let mut error: Option<String> = None;

		if self.empty_since.is_some_and(|t| t.elapsed() > EMPTY_CHANNEL_GRACE)
			&& self.current.as_ref().is_some_and(|c| c.status == PlaybackStatus::Playing)
		{
			self.auto_pause().await;
			publish = true;
		}

		if let Some(c) = &mut self.current {
			if c.status == PlaybackStatus::Playing {
				let (cur_pos, cur_dur) = (c.position(), c.duration());
				let is_live = c.stream.as_ref().map(|s| s.is_live).unwrap_or(false);
				if let Some(dec) = &mut c.decoder {
					if !c.prebuffered {
						if dec.buffered() >= PREBUFFER_FRAMES || dec.is_finished() {
							c.prebuffered = true;
							publish = true;
						}
					}
					if c.prebuffered {
						if late > LATE_TICK {
							c.stats.late_ticks += 1;
							c.stats.max_late_ms = c.stats.max_late_ms.max(late.as_millis() as u64);
						}
						match dec.pull() {
							Pull::Frame(pcm) => {
								c.frames_played += 1;
								c.stats.frames += 1;
								c.starved_ticks = 0;
								music = Some(pcm);
								let pos = c.position();
								if let Some(seg) = c.segments.iter().find(|s| pos >= s.start && pos < s.end - 0.1) {
									debug!(category = %seg.category, from = pos, to = seg.end, "sponsorblock skip");
									skip_to = Some(seg.end);
								}
							}
							Pull::Starved => {
								if c.starved_ticks == 0 {
									c.stats.stalls += 1;
								}
								c.stats.stall_ticks += 1;
								c.starved_ticks += 1;
								if c.starved_ticks == 150 {
									warn!(title = %c.item.track.title, "audio starved for 3 s");
								}
								if c.starved_ticks > 1500 {
									// 30 s without data → restart the stream
									warn!("stream stalled, restarting");
									retry = Some((c.position(), c.pipe_fallback));
								}
							}
							Pull::Ended => {
								let pos = cur_pos;
								let dur = cur_dur;
								let err = dec.error_tail();
								let produced = dec.produced_frames;
								let ended_early = dur.map(|d| pos < d - 10.0).unwrap_or(false);
								if produced == 0 && c.retries < MAX_RETRIES {
									// Nothing decoded: likely an expired/403 URL → re-resolve or pipe.
									warn!(error = %err, "decoder produced no audio, retrying");
									retry = Some((c.base_pos, true));
								} else if ended_early && c.retries < MAX_RETRIES && !is_live {
									warn!(pos, ?dur, error = %err, "stream ended early, resuming");
									retry = Some((pos, c.pipe_fallback));
								} else {
									if produced == 0 && !err.is_empty() {
										error = Some(format!("{}: {}", c.item.track.title, err.lines().last().unwrap_or("")));
									}
									finished = true;
								}
							}
						}
					}
				} else if c.stream.is_some() {
					// decoder gone (seek past end) → finished
					finished = true;
				}
			}
		}

		let has_music = music.is_some();
		let (sfx, sfx_ended) = pull_overlay(&mut self.sfx, "sound");
		// Duck while speech is on, including while the TTS server synthesizes, and hold the
		// speech back until the music is down so the first words aren't buried.
		let duck_to = match (&self.speech, self.greeting) {
			(None, _) => 1.0,
			(Some(_), true) => self.cfg.greet_duck,
			(Some(_), false) => self.cfg.tts_duck,
		};
		let duck_from = self.duck;
		let step = if duck_to < self.duck { DUCK_DOWN } else { DUCK_UP };
		self.duck += (duck_to - self.duck).clamp(-step, step);
		let ducked = !has_music || self.duck <= duck_to + 1e-3;
		let (speech, speech_ended) = if ducked { pull_overlay(&mut self.speech, "speech") } else { (None, false) };
		if speech_ended {
			self.start_speech();
		}
		if (sfx_ended || speech_ended) && self.sfx.is_none() && self.speech.is_none() && !self.current.as_ref().is_some_and(|c| c.talking) {
			// Stop talking unless the music keeps going.
			let _ = self.audio_tx.try_send(AudioOut::End);
		}
		if has_music || sfx.is_some() || speech.is_some() {
			let tts_gain = self.cfg.tts_volume;
			// Mix in f32 and clip once, at the end.
			let pcm: Frame = (0..FRAME_LEN)
				.map(|i| {
					// Ramp the duck gain across the frame so the fade doesn't click.
					let duck = duck_from + (self.duck - duck_from) * (i as f32 / FRAME_LEN as f32);
					// Only the music follows the volume lever; speech and sounds keep their level.
					let m = music.as_ref().map_or(0.0, |f| f[i] as f32 * duck * self.volume);
					let s = sfx.as_ref().map_or(0.0, |f| f[i] as f32 * self.sfx_gain);
					let v = speech.as_ref().map_or(0.0, |f| f[i] as f32 * tts_gain);
					(m + s + v).clamp(i16::MIN as f32, i16::MAX as f32) as i16
				})
				.collect();
			match self.encoder.encode(&pcm[..FRAME_LEN], &mut self.opus_buf) {
				Ok(len) => {
					let sent = self.audio_tx.try_send(AudioOut::Frame(self.opus_buf[..len].to_vec())).is_ok();
					if let Some(c) = self.current.as_mut().filter(|_| has_music) {
						if sent {
							c.talking = true;
						} else {
							c.stats.dropped += 1;
						}
					}
				}
				Err(e) => warn!(error = %e, "opus encode failed"),
			}
		}

		if let Some(pos) = skip_to {
			self.seek(pos);
			publish = true;
		}
		if let Some((pos, use_pipe)) = retry {
			self.retry_current(pos, use_pipe).await;
			publish = true;
		}
		if let Some(msg) = error {
			self.report_error(msg);
		}
		if finished {
			let title = self.current.as_ref().map(|c| c.item.track.title.clone()).unwrap_or_default();
			info!(title = %title, "track finished");
			self.finish_current().await;
			self.start_next().await;
			publish = true;
		}
		if publish || (self.current.is_some() && self.last_publish.elapsed() > Duration::from_secs(3)) {
			self.publish();
		}
	}

	/// Starts the next queued speech message, skipping ones that can't start.
	fn start_speech(&mut self) {
		while let Some((speech, by)) = self.speeches.pop_front() {
			let gain = if speech.greeting { self.cfg.greet_volume } else { 1.0 };
			match Decoder::spawn_tts(&self.cfg, &speech.text, &speech.voice, gain) {
				Ok(d) => {
					self.speech = Some(d);
					self.greeting = speech.greeting;
					if speech.logged {
						self.log(by, EventKind::Tts { text: speech.text, voice: speech.voice });
					}
					return;
				}
				Err(e) => warn!(error = %e, "could not start speech"),
			}
		}
	}

	async fn retry_current(&mut self, pos: f64, use_pipe: bool) {
		let cfg = self.cfg.clone();
		let Some(c) = &mut self.current else { return };
		c.retries += 1;
		if let Some(d) = c.decoder.take() {
			d.kill().await;
		}
		c.base_pos = pos;
		c.frames_played = 0;
		c.prebuffered = false;
		c.starved_ticks = 0;
		self.stream_cache.remove(&c.item.track.url);
		let direct = c.stream.as_ref().map(|s| s.direct).unwrap_or(false);
		if use_pipe && !direct {
			c.pipe_fallback = true;
			match Decoder::spawn_pipe(&cfg, &c.item.track.url, pos) {
				Ok(d) => c.decoder = Some(d),
				Err(e) => {
					self.report_error(format!("{e:#}"));
					self.finish_current().await;
					self.start_next().await;
				}
			}
		} else {
			// Re-resolve the stream URL and restart ffmpeg from `pos`.
			c.status = PlaybackStatus::Loading;
			let gen = c.gen;
			let track = c.item.track.clone();
			self.spawn_load(gen, track, pos);
		}
	}
}

/// Next frame of a soundboard clip or speech, if one is playing and has data,
/// and whether it just ended.
fn pull_overlay(slot: &mut Option<Decoder>, what: &str) -> (Option<Frame>, bool) {
	let Some(dec) = slot.as_mut() else { return (None, false) };
	match dec.pull() {
		Pull::Frame(f) => (Some(f), false),
		Pull::Starved => (None, false),
		Pull::Ended => {
			if dec.produced_frames == 0 {
				warn!(error = %dec.error_tail(), "{what} produced no audio");
			}
			if let Some(d) = slot.take() {
				tokio::spawn(d.kill());
			}
			(None, true)
		}
	}
}

/// Whether queueing music should resume the current track: yes after a manual
/// pause, no after an auto-pause (nobody listening; listeners resume it).
fn resume_on_add(status: Option<PlaybackStatus>, auto_paused: bool) -> bool {
	status == Some(PlaybackStatus::Paused) && !auto_paused
}

/// yt-dlp errors that only concern one video (region lock, removed, private,
/// members-only, ...), as opposed to the resolver itself being broken.
fn is_track_unavailable(msg: &str) -> bool {
	const PATTERNS: &[&str] = &[
		"not made this video available in your country",
		"not available in your country",
		"blocked it in your country",
		"Video unavailable",
		"This video is unavailable",
		"This video is not available",
		"Private video",
		"has been removed",
		"account associated with this video has been terminated",
		"copyright",
		"members-only",
		"Join this channel",
		"Sign in to confirm your age",
		"age-restricted",
		"Premieres in",
		"live event will begin",
	];
	PATTERNS.iter().any(|p| msg.contains(p))
}

#[cfg(test)]
mod tests {
	use super::{is_track_unavailable, resume_on_add};
	use crate::model::PlaybackStatus;

	#[test]
	fn add_resumes_only_a_manual_pause() {
		assert!(resume_on_add(Some(PlaybackStatus::Paused), false));
		assert!(!resume_on_add(Some(PlaybackStatus::Paused), true));
		assert!(!resume_on_add(Some(PlaybackStatus::Playing), false));
		assert!(!resume_on_add(Some(PlaybackStatus::Loading), false));
		assert!(!resume_on_add(None, false));
	}

	#[test]
	fn classifies_per_track_errors() {
		assert!(is_track_unavailable(
			"yt-dlp: [youtube] abc: The uploader has not made this video available in your country"
		));
		assert!(is_track_unavailable("yt-dlp: [youtube] abc: Video unavailable. This video is private"));
		assert!(!is_track_unavailable("yt-dlp timed out"));
		assert!(!is_track_unavailable("yt-dlp: [youtube] abc: Sign in to confirm you're not a bot"));
	}
}
