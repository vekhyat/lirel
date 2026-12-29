//! Linux MPRIS2 D-Bus service backed by zbus with its default runtime.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use lyra_core::{PlayerStatus, Track};
use zbus::object_server::SignalEmitter;
use zbus::{Connection, block_on};
use zbus::{ObjectPath, OwnedVariant, Variant};

use crate::state::{MetadataSnapshot, PlayerSnapshot, UpdateDiff};
use crate::{BUS_NAME, Command, MprisError, OBJECT_PATH, RepeatMode, validate_play_tracks};

const PROPERTIES_INTERFACE: &str = "org.freedesktop.DBus.Properties";
const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

/// Queues commands for the dispatcher thread, in the order the interface methods run.
///
/// The methods run on zbus's executor, where `block_on` panics. The application's handler may
/// call [`PlatformMpris::update`], which needs `block_on`, so it has to run on another thread.
///
/// Only the served interfaces hold one, so the dispatcher ends when the connection drops them.
#[derive(Clone)]
struct CommandQueue(Sender<Command>);

impl CommandQueue {
    fn push(&self, command: Command) {
        if let Err(mpsc::SendError(command)) = self.0.send(command) {
            log::warn!("MPRIS2 command handler has stopped; ignoring {command:?}");
        }
    }
}

/// Runs `on_command` for each queued command until every [`CommandQueue`] is gone.
///
/// Nothing joins this thread. The last handle can be dropped by the handler itself, or by a
/// caller holding a lock the handler is waiting for, and a join would deadlock in both cases.
fn spawn_dispatcher(
    commands: Receiver<Command>,
    on_command: impl Fn(Command) + Send + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("mpris-commands".into())
        .spawn(move || commands.into_iter().for_each(on_command))
        .map(drop)
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn insert_val<'a>(
    map: &mut HashMap<String, OwnedVariant>,
    key: &str,
    value: impl Into<Variant<'a>>,
) {
    if let Ok(owned) = OwnedVariant::try_from(value.into()) {
        map.insert(key.to_string(), owned);
    }
}

fn metadata_to_dbus_map(meta: &MetadataSnapshot) -> HashMap<String, OwnedVariant> {
    let mut map: HashMap<String, OwnedVariant> = HashMap::with_capacity(9);
    if let Some(track_id) = &meta.track_id
        && let Ok(path) = ObjectPath::try_from(track_id.as_str())
    {
        insert_val(&mut map, "mpris:trackid", path);
    }
    if let Some(length_us) = meta.length_us {
        map.insert("mpris:length".to_string(), OwnedVariant::from(length_us));
    }
    if let Some(art_url) = &meta.art_url {
        insert_val(&mut map, "mpris:artUrl", art_url.as_str());
    }
    if let Some(title) = &meta.title {
        insert_val(&mut map, "xesam:title", title.as_str());
    }
    if let Some(artist) = &meta.artist {
        insert_val(&mut map, "xesam:artist", [artist.as_str()].as_slice());
    }
    if let Some(album) = &meta.album {
        insert_val(&mut map, "xesam:album", album.as_str());
    }
    if let Some(track_number) = meta.track_number {
        map.insert(
            "xesam:trackNumber".to_string(),
            OwnedVariant::from(track_number),
        );
    }
    if let Some(disc_number) = meta.disc_number {
        map.insert(
            "xesam:discNumber".to_string(),
            OwnedVariant::from(disc_number),
        );
    }
    if let Some(lossless_label) = &meta.lossless_label {
        insert_val(
            &mut map,
            "xesam:comment",
            [lossless_label.as_str()].as_slice(),
        );
    }
    map
}

// ── org.mpris.MediaPlayer2 ───────────────────────────────────────────────────

struct MediaPlayer2 {
    commands: CommandQueue,
}

// Dispatch inline so pipelined calls stay in arrival order across interfaces.
#[zbus::interface(name = "org.mpris.MediaPlayer2", spawn = false)]
impl MediaPlayer2 {
    fn raise(&self) {
        self.commands.push(Command::Raise);
    }
    fn quit(&self) {
        self.commands.push(Command::Quit);
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_raise(&self) -> bool {
        true
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn identity(&self) -> &'static str {
        "Lyra"
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn desktop_entry(&self) -> &'static str {
        lyra_core::DESKTOP_ID
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

// ── org.mpris.MediaPlayer2.Player ────────────────────────────────────────────

struct MediaPlayer2Player {
    state: Arc<Mutex<PlayerSnapshot>>,
    emit_lock: Arc<async_lock::Mutex<()>>,
    commands: CommandQueue,
}

// Dispatch inline so async methods waiting on `emit_lock` (Seek, SetPosition)
// cannot be overtaken by pipelined synchronous calls like Next.
#[zbus::interface(name = "org.mpris.MediaPlayer2.Player", spawn = false)]
impl MediaPlayer2Player {
    fn next(&self) {
        self.commands.push(Command::Next);
    }
    fn previous(&self) {
        self.commands.push(Command::Previous);
    }
    fn pause(&self) {
        self.commands.push(Command::Pause);
    }
    fn play_pause(&self) {
        self.commands.push(Command::PlayPause);
    }
    fn stop(&self) {
        self.commands.push(Command::Stop);
    }
    fn play(&self) {
        self.commands.push(Command::Play);
    }

    async fn seek(&self, offset: i64) {
        let command = {
            let _emit = self.emit_lock.lock().await;
            lock_unpoisoned(&self.state).seek(offset, Instant::now())
        };
        if let Some(command) = command {
            self.commands.push(command);
        }
    }

    async fn set_position(&self, track_id: ObjectPath<'_>, position: i64) {
        let valid_pos = {
            let _emit = self.emit_lock.lock().await;
            let mut state = lock_unpoisoned(&self.state);
            let valid = state.validate_set_position(track_id.as_str(), position);
            if let Some(pos) = valid {
                state.hold_position(pos, Instant::now());
            }
            valid
        };
        if let Some(pos) = valid_pos {
            self.commands.push(Command::SetPosition(pos));
        }
    }

    fn open_uri(&self, _uri: &str) {}

    #[zbus(signal)]
    async fn seeked(emitter: &SignalEmitter<'_>, position: i64) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> &'static str {
        lock_unpoisoned(&self.state).playback_status.as_str()
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_rate(&self, _rate: f64) {}

    #[zbus(property)]
    fn shuffle(&self) -> bool {
        lock_unpoisoned(&self.state).shuffle
    }

    #[zbus(property)]
    fn set_shuffle(&self, on: bool) {
        // zbus announces the value right after this. The player corrects it if it refuses.
        lock_unpoisoned(&self.state).shuffle = on;
        self.commands.push(Command::SetShuffle(on));
    }

    #[zbus(property)]
    fn loop_status(&self) -> &'static str {
        lock_unpoisoned(&self.state).repeat.loop_status()
    }

    #[zbus(property)]
    fn set_loop_status(&self, value: &str) -> zbus::fdo::Result<()> {
        let repeat = RepeatMode::from_loop_status(value)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("unknown LoopStatus".into()))?;
        lock_unpoisoned(&self.state).repeat = repeat;
        self.commands.push(Command::SetRepeat(repeat));
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedVariant> {
        let meta = Arc::clone(&lock_unpoisoned(&self.state).metadata);
        metadata_to_dbus_map(&meta)
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        lock_unpoisoned(&self.state).volume
    }

    #[zbus(property)]
    async fn set_volume(&self, value: f64) -> zbus::fdo::Result<()> {
        if !value.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "volume must be finite".into(),
            ));
        }
        let clamped = value.clamp(0.0, 1.0);
        {
            let _emit = self.emit_lock.lock().await;
            lock_unpoisoned(&self.state).hold_volume(clamped, Instant::now());
        }
        self.commands.push(Command::SetVolume(clamped));
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        lock_unpoisoned(&self.state).live_position_us(Instant::now())
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        lock_unpoisoned(&self.state).can_go_next
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        lock_unpoisoned(&self.state).can_go_previous
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        lock_unpoisoned(&self.state).can_play
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        lock_unpoisoned(&self.state).can_pause
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        lock_unpoisoned(&self.state).can_seek
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

// ── org.lyra.Control ─────────────────────────────────────────────────────────

struct LyraControl {
    state: Arc<Mutex<PlayerSnapshot>>,
    commands: CommandQueue,
}

// Dispatch inline so pipelined calls stay in arrival order across interfaces.
#[zbus::interface(name = "org.lyra.Control", spawn = false)]
impl LyraControl {
    fn status_json(&self) -> String {
        let status = lock_unpoisoned(&self.state).control_status(Instant::now());
        serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string())
    }

    fn queue_json(&self) -> String {
        let queue = lock_unpoisoned(&self.state).control_queue();
        serde_json::to_string(&queue).unwrap_or_else(|_| "[]".to_string())
    }

    fn play_track(&self, track_id: &str) -> zbus::fdo::Result<()> {
        let id = track_id.trim();
        if id.is_empty() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "track_id must not be empty".into(),
            ));
        }
        self.commands.push(Command::PlayTrack(id.to_string()));
        Ok(())
    }

    fn play_tracks(&self, track_ids: Vec<String>, start: u32) -> zbus::fdo::Result<()> {
        let (ids, start_idx) = validate_play_tracks(&track_ids, start)
            .map_err(|msg| zbus::fdo::Error::InvalidArgs(msg.into()))?;
        self.commands.push(Command::PlayTracks {
            track_ids: ids,
            start: start_idx,
        });
        Ok(())
    }

    fn play_queue_item(&self, shown: Vec<String>) {
        self.commands.push(Command::PlayQueueItem(shown));
    }

    fn set_volume(&self, volume: f64) -> zbus::fdo::Result<()> {
        if !volume.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "volume must be finite".into(),
            ));
        }
        let clamped = volume.clamp(0.0, 1.0);
        {
            let mut state = lock_unpoisoned(&self.state);
            state.hold_volume(clamped, Instant::now());
            // Unlike for the MPRIS property, zbus announces nothing here.
            state.announce_volume = true;
        }
        self.commands.push(Command::SetVolume(clamped));
        Ok(())
    }
}

// ── Handle ───────────────────────────────────────────────────────────────────

struct Inner {
    conn: Connection,
    state: Arc<Mutex<PlayerSnapshot>>,
    emit_lock: Arc<async_lock::Mutex<()>>,
    warned_emit_err: AtomicBool,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mpris")
            .field("bus_name", &BUS_NAME)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PlatformMpris {
    inner: Arc<Inner>,
}

fn bus_err(e: zbus::Error) -> MprisError {
    MprisError::Bus(e.to_string())
}

impl PlatformMpris {
    pub(crate) fn start(
        on_command: impl Fn(Command) + Send + Sync + 'static,
    ) -> Result<Self, MprisError> {
        let (commands, queued) = mpsc::channel();
        let commands = CommandQueue(commands);
        let state = Arc::new(Mutex::new(PlayerSnapshot::default()));
        // Signal writes can drive service callbacks on this same runtime. A
        // synchronous mutex across an awaited write could deadlock Seek or
        // SetVolume; await this lock in both publishers and bus methods.
        let emit_lock = Arc::new(async_lock::Mutex::new(()));

        let root_iface = MediaPlayer2 {
            commands: commands.clone(),
        };
        let player_iface = MediaPlayer2Player {
            state: Arc::clone(&state),
            emit_lock: Arc::clone(&emit_lock),
            commands: commands.clone(),
        };
        let control_iface = LyraControl {
            state: Arc::clone(&state),
            commands,
        };

        // zbus 6.9 transfers live connections to its helper thread when
        // block_on returns; MPRIS therefore continues serving idle players.
        let conn = block_on(async {
            zbus::connection::Builder::session()
                .name(BUS_NAME)
                .serve_at(OBJECT_PATH, root_iface)
                .serve_at(OBJECT_PATH, player_iface)
                .serve_at(OBJECT_PATH, control_iface)
                .build()
                .await
        })
        .map_err(bus_err)?;
        // Commands that arrived since the name was taken are waiting in the queue.
        spawn_dispatcher(queued, on_command).map_err(MprisError::Dispatcher)?;

        log::debug!("MPRIS2 service registered on session bus as {BUS_NAME}");
        Ok(Self {
            inner: Arc::new(Inner {
                conn,
                state,
                emit_lock,
                warned_emit_err: AtomicBool::new(false),
            }),
        })
    }

    pub(crate) fn update(
        &self,
        track: Option<&Track>,
        status: &PlayerStatus,
        volume: f64,
        can_next: bool,
        can_prev: bool,
    ) {
        block_on(async {
            let _emit_guard = self.inner.emit_lock.lock().await;
            let diff = {
                let mut state = lock_unpoisoned(&self.inner.state);
                state.apply_update(track, status, volume, can_next, can_prev, Instant::now())
            };
            if diff.has_property_changes() || diff.seeked_us.is_some() {
                self.emit_diff(&diff).await;
            }
        });
    }

    pub(crate) fn update_control(
        &self,
        shuffle: bool,
        repeat: RepeatMode,
        current: Option<&Track>,
        upcoming: &[&Track],
    ) {
        block_on(async {
            let _emit_guard = self.inner.emit_lock.lock().await;
            let diff = lock_unpoisoned(&self.inner.state)
                .apply_control(shuffle, repeat, current, upcoming);
            if diff.has_property_changes() {
                self.emit_diff(&diff).await;
            }
        });
    }

    async fn emit_diff(&self, diff: &UpdateDiff) {
        if diff.has_property_changes() {
            let mut changed: HashMap<&'static str, OwnedVariant> = HashMap::with_capacity(8);
            if let Some(status) = diff.playback_status
                && let Ok(val) = OwnedVariant::try_from(Variant::from(status.as_str()))
            {
                changed.insert("PlaybackStatus", val);
            }
            if let Some(meta) = &diff.metadata
                && let Ok(val) = OwnedVariant::try_from(Variant::from(metadata_to_dbus_map(meta)))
            {
                changed.insert("Metadata", val);
            }
            if let Some(repeat) = diff.repeat
                && let Ok(val) = OwnedVariant::try_from(Variant::from(repeat.loop_status()))
            {
                changed.insert("LoopStatus", val);
            }
            if let Some(volume) = diff.volume {
                changed.insert("Volume", OwnedVariant::from(volume));
            }
            for (name, val) in [
                ("CanGoNext", diff.can_go_next),
                ("CanGoPrevious", diff.can_go_previous),
                ("CanPlay", diff.can_play),
                ("CanPause", diff.can_pause),
                ("CanSeek", diff.can_seek),
                ("Shuffle", diff.shuffle),
            ] {
                if let Some(v) = val {
                    changed.insert(name, OwnedVariant::from(v));
                }
            }
            if !changed.is_empty() {
                let invalidated: &[&str] = &[];
                if let Err(err) = self
                    .inner
                    .conn
                    .emit_signal(
                        None::<&str>,
                        OBJECT_PATH,
                        PROPERTIES_INTERFACE,
                        "PropertiesChanged",
                        &(PLAYER_INTERFACE, changed, invalidated),
                    )
                    .await
                {
                    self.warn_emit_once(&err);
                }
            }
        }

        if let Some(pos_us) = diff.seeked_us
            && let Err(err) = self
                .inner
                .conn
                .emit_signal(
                    None::<&str>,
                    OBJECT_PATH,
                    PLAYER_INTERFACE,
                    "Seeked",
                    &(pos_us,),
                )
                .await
        {
            self.warn_emit_once(&err);
        }
    }

    fn warn_emit_once(&self, err: &zbus::Error) {
        if !self.inner.warned_emit_err.swap(true, Ordering::Relaxed) {
            log::warn!("MPRIS2 signal emission failed: {err}");
        }
    }
}
