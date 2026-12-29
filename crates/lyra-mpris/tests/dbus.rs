//! End-to-end MPRIS2 D-Bus integration test.
//!
//! Run under a dedicated session bus:
//! ```sh
//! dbus-run-session -- cargo test -p lyra-mpris -- --include-ignored
//! ```
#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use futures_lite::StreamExt;
use lyra_core::{Artwork, AudioTraits, PlayerState, PlayerStatus, StreamQuality, Track};
use lyra_mpris::{
    BUS_NAME, CONTROL_INTERFACE, Command, ControlStatus, Mpris, OBJECT_PATH, QueueEntry, RepeatMode,
};
use zbus::proxy::CacheProperties;
use zbus::{Connection, Proxy, block_on};
use zbus::{ObjectPath, OwnedObjectPath, OwnedVariant, Variant};

fn sample_track() -> Track {
    Track {
        id: "1440935467".to_string(),
        title: "Nights".to_string(),
        artist: "Frank Ocean".to_string(),
        album: "Blonde".to_string(),
        album_id: Some("1146195596".to_string()),
        artist_id: Some("442122051".to_string()),
        duration_ms: 215_000,
        track_number: Some(9),
        disc_number: Some(1),
        explicit: true,
        artwork: Some(Artwork {
            url_template: "https://is1-ssl.mzstatic.com/image/thumb/Music/{w}x{h}{c}.{f}"
                .to_string(),
            width: 3000,
            height: 3000,
            ..Default::default()
        }),
        traits: AudioTraits {
            lossless: true,
            hi_res_lossless: true,
            atmos: false,
            dolby_audio: false,
        },
        is_music_video: false,
        in_library: false,
        date_added: None,
        ..Track::default()
    }
}

/// Both tests register the same well-known name; cargo runs them in parallel.
fn bus_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

fn recv_cmd(rx: &mpsc::Receiver<Command>) -> Command {
    rx.recv_timeout(Duration::from_secs(2))
        .expect("timed out waiting for MPRIS command callback")
}

#[test]
#[ignore = "requires a D-Bus session bus; run with `dbus-run-session -- cargo test -p lyra-mpris -- --include-ignored`"]
fn dbus_mpris_service_roundtrip_and_commands() {
    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    let mpris = Mpris::start(move |cmd| {
        let _ = tx.send(cmd);
    })
    .expect("failed to register MPRIS service on session bus");

    let track = sample_track();
    let lossless_status = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(30),
        duration: Duration::from_millis(track.duration_ms),
        disconnected_output: None,
        quality: Some(StreamQuality {
            codec: "alac".to_string(),
            sample_rate: Some(192_000),
            bit_depth: Some(24),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        }),
        track_id: None,
        ..Default::default()
    };

    mpris.update(Some(&track), &lossless_status, 0.75, true, false);

    // Connect an independent client to the session bus and inspect our service.
    let client = block_on(Connection::session()).expect("failed to connect client to session bus");

    let root_proxy = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.mpris.MediaPlayer2")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("failed to construct root proxy");
    let player_proxy = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.mpris.MediaPlayer2.Player")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("failed to construct player proxy");

    // ── org.mpris.MediaPlayer2 properties ────────────────────────────────────
    assert_eq!(
        block_on(root_proxy.get_property::<String>("Identity")).unwrap(),
        "Lirel"
    );
    assert_eq!(
        block_on(root_proxy.get_property::<String>("DesktopEntry")).unwrap(),
        "lyra"
    );
    assert!(block_on(root_proxy.get_property::<bool>("CanRaise")).unwrap());
    assert!(block_on(root_proxy.get_property::<bool>("CanQuit")).unwrap());
    assert!(!block_on(root_proxy.get_property::<bool>("HasTrackList")).unwrap());

    // ── org.mpris.MediaPlayer2.Player properties ─────────────────────────────
    assert_eq!(
        block_on(player_proxy.get_property::<String>("PlaybackStatus")).unwrap(),
        "Playing"
    );
    assert!((block_on(player_proxy.get_property::<f64>("Volume")).unwrap() - 0.75).abs() < 1e-6);
    assert!((block_on(player_proxy.get_property::<f64>("Rate")).unwrap() - 1.0).abs() < 1e-6);
    assert!(block_on(player_proxy.get_property::<bool>("CanGoNext")).unwrap());
    assert!(!block_on(player_proxy.get_property::<bool>("CanGoPrevious")).unwrap());
    assert!(block_on(player_proxy.get_property::<bool>("CanPlay")).unwrap());
    assert!(block_on(player_proxy.get_property::<bool>("CanPause")).unwrap());
    assert!(block_on(player_proxy.get_property::<bool>("CanSeek")).unwrap());
    assert!(block_on(player_proxy.get_property::<bool>("CanControl")).unwrap());

    let pos_us: i64 = block_on(player_proxy.get_property("Position")).unwrap();
    assert!(
        (30_000_000..35_000_000).contains(&pos_us),
        "unexpected live Position: {pos_us}"
    );

    let metadata: HashMap<String, OwnedVariant> =
        block_on(player_proxy.get_property("Metadata")).unwrap();
    let track_id = OwnedObjectPath::try_from(metadata["mpris:trackid"].try_clone().unwrap())
        .expect("mpris:trackid must be an ObjectPath");
    assert_eq!(track_id.as_str(), "/app/lyra/track/1440935467");
    assert_eq!(
        i64::try_from(&metadata["mpris:length"]).unwrap(),
        215_000_000
    );
    assert_eq!(
        String::try_from(metadata["mpris:artUrl"].try_clone().unwrap()).unwrap(),
        "https://is1-ssl.mzstatic.com/image/thumb/Music/512x512bb.jpg"
    );
    assert_eq!(
        String::try_from(metadata["xesam:title"].try_clone().unwrap()).unwrap(),
        "Nights"
    );
    assert_eq!(
        Vec::<String>::try_from(metadata["xesam:artist"].try_clone().unwrap()).unwrap(),
        vec!["Frank Ocean".to_string()]
    );
    assert_eq!(
        String::try_from(metadata["xesam:album"].try_clone().unwrap()).unwrap(),
        "Blonde"
    );
    assert_eq!(i32::try_from(&metadata["xesam:trackNumber"]).unwrap(), 9);
    assert_eq!(i32::try_from(&metadata["xesam:discNumber"]).unwrap(), 1);
    assert_eq!(
        Vec::<String>::try_from(metadata["xesam:comment"].try_clone().unwrap()).unwrap(),
        vec!["24-bit/192 kHz ALAC".to_string()]
    );

    // Optional real-world check with `playerctl -p lyra metadata` when installed.
    if let Ok(out) = std::process::Command::new("playerctl")
        .args(["-p", "lyra", "metadata"])
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "playerctl -p lyra metadata failed: stdout={stdout} stderr={stderr}"
        );
        eprintln!("--- playerctl -p lyra metadata ---\n{stdout}---");
        assert!(stdout.contains("xesam:title") && stdout.contains("Nights"));
        assert!(stdout.contains("xesam:artist") && stdout.contains("Frank Ocean"));
        assert!(stdout.contains("xesam:album") && stdout.contains("Blonde"));
        assert!(stdout.contains("mpris:artUrl") && stdout.contains("512x512bb.jpg"));
        assert!(stdout.contains("xesam:comment") && stdout.contains("24-bit/192 kHz ALAC"));
    }

    // ── Subscribe to PropertiesChanged + Seeked signals before triggering updates ──
    let props_proxy = block_on(Proxy::new(
        &client,
        BUS_NAME,
        OBJECT_PATH,
        "org.freedesktop.DBus.Properties",
    ))
    .expect("failed to construct Properties proxy");
    let mut props_signals = block_on(props_proxy.receive_signal("PropertiesChanged"))
        .expect("failed to subscribe to PropertiesChanged");
    let mut seeked_signals =
        block_on(player_proxy.receive_signal("Seeked")).expect("failed to subscribe to Seeked");

    // ── Fire D-Bus commands and verify callback delivery ─────────────────────
    block_on(player_proxy.call_noreply("PlayPause", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::PlayPause);

    block_on(player_proxy.call_noreply("Seek", &(5_000_000i64,))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Seek(5_000_000));

    block_on(player_proxy.call_noreply("Seek", &(-2_500_000i64,))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Seek(-2_500_000));

    let valid_path = ObjectPath::try_from("/app/lyra/track/1440935467").unwrap();
    block_on(player_proxy.call_noreply("SetPosition", &(&valid_path, 90_000_000i64))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::SetPosition(Duration::from_secs(90)));

    // Mismatched track id must be ignored per MPRIS2 spec.
    let wrong_path = ObjectPath::try_from("/app/lyra/track/different").unwrap();
    block_on(player_proxy.call_noreply("SetPosition", &(&wrong_path, 90_000_000i64))).unwrap();

    block_on(player_proxy.call_noreply("Play", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Play);

    block_on(player_proxy.call_noreply("Pause", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Pause);

    block_on(player_proxy.call_noreply("Stop", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Stop);

    block_on(player_proxy.call_noreply("Next", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Next);

    block_on(player_proxy.call_noreply("Previous", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Previous);

    block_on(player_proxy.set_property("Volume", 0.42f64)).unwrap();
    assert_eq!(recv_cmd(&rx), Command::SetVolume(0.42));
    assert!((block_on(player_proxy.get_property::<f64>("Volume")).unwrap() - 0.42).abs() < 1e-6);

    // Consume the Volume PropertiesChanged emitted by set_property.
    let vol_sig = block_on(props_signals.next()).expect("expected Volume PropertiesChanged");
    let (iface, changed, _invalidated): (String, HashMap<String, OwnedVariant>, Vec<String>) =
        vol_sig.body().deserialize().unwrap();
    assert_eq!(iface, "org.mpris.MediaPlayer2.Player");
    assert!(changed.contains_key("Volume"));

    block_on(root_proxy.call_noreply("Raise", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Raise);

    block_on(root_proxy.call_noreply("Quit", &())).unwrap();
    assert_eq!(recv_cmd(&rx), Command::Quit);

    // ── Verify PropertiesChanged diffing + Seeked signal on update() ─────────
    let seeked_paused_status = PlayerStatus {
        state: PlayerState::Paused,
        position: Duration::from_secs(95), // jumped >1.5s from ~30s
        duration: Duration::from_millis(track.duration_ms),
        disconnected_output: Some("Headphones".into()),
        quality: Some(StreamQuality {
            codec: "alac".to_string(),
            sample_rate: Some(192_000),
            bit_depth: Some(24),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        }),
        track_id: None,
        ..Default::default()
    };
    mpris.update(Some(&track), &seeked_paused_status, 0.42, true, false);

    let sig = block_on(props_signals.next()).expect("expected PlaybackStatus PropertiesChanged");
    let (iface, changed, invalidated): (String, HashMap<String, OwnedVariant>, Vec<String>) =
        sig.body().deserialize().unwrap();
    assert_eq!(iface, "org.mpris.MediaPlayer2.Player");
    assert!(invalidated.is_empty());
    assert_eq!(
        changed.keys().cloned().collect::<Vec<_>>(),
        vec!["PlaybackStatus".to_string()],
        "only PlaybackStatus should be in PropertiesChanged, got {:?}",
        changed.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        String::try_from(changed["PlaybackStatus"].try_clone().unwrap()).unwrap(),
        "Paused"
    );

    let seek_sig = block_on(seeked_signals.next()).expect("expected Seeked signal");
    let seek_pos: i64 = seek_sig.body().deserialize().unwrap();
    assert_eq!(seek_pos, 95_000_000);

    // Switching to lossy AAC drops xesam:comment from Metadata.
    let aac_status = PlayerStatus {
        quality: Some(StreamQuality {
            codec: "aac".to_string(),
            sample_rate: None,
            bit_depth: None,
            bitrate_kbps: Some(256),
            channels: Some(2),
            spatial: false,
        }),
        ..seeked_paused_status
    };
    mpris.update(Some(&track), &aac_status, 0.42, true, false);

    let meta_sig = block_on(props_signals.next()).expect("expected Metadata PropertiesChanged");
    let (_iface, changed, _inv): (String, HashMap<String, OwnedVariant>, Vec<String>) =
        meta_sig.body().deserialize().unwrap();
    assert_eq!(
        changed.keys().cloned().collect::<Vec<_>>(),
        vec!["Metadata".to_string()]
    );
    let updated_meta: HashMap<String, OwnedVariant> =
        block_on(player_proxy.get_property("Metadata")).unwrap();
    assert!(
        !updated_meta.contains_key("xesam:comment"),
        "xesam:comment must be omitted for lossy AAC"
    );
}

#[test]
#[ignore = "requires a D-Bus session bus; run with `dbus-run-session -- cargo test -p lyra-mpris -- --include-ignored`"]
fn stale_status_does_not_rewind_volume_or_seek() {
    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    let mpris = Mpris::start(move |cmd| {
        let _ = tx.send(cmd);
    })
    .expect("register MPRIS");

    let track = sample_track();
    let playing = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(30),
        duration: Duration::from_millis(track.duration_ms),
        disconnected_output: None,
        quality: None,
        track_id: None,
        ..Default::default()
    };
    mpris.update(Some(&track), &playing, 0.8, false, false);

    let client = block_on(Connection::session()).expect("client bus");
    let player_proxy = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.mpris.MediaPlayer2.Player")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("player proxy");

    block_on(player_proxy.set_property("Volume", 0.25f64)).unwrap();
    assert_eq!(recv_cmd(&rx), Command::SetVolume(0.25));

    // Status tick still carrying the pre-command slider value.
    mpris.update(Some(&track), &playing, 0.8, false, false);
    let volume: f64 = block_on(player_proxy.get_property("Volume")).unwrap();
    assert!(
        (volume - 0.25).abs() < 1e-6,
        "stale tick rewound Volume to {volume}"
    );

    let path = ObjectPath::try_from("/app/lyra/track/1440935467").unwrap();
    block_on(player_proxy.call_noreply("SetPosition", &(&path, 80_000_000i64))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::SetPosition(Duration::from_secs(80)));

    let mut seeked = block_on(player_proxy.receive_signal("Seeked")).expect("subscribe Seeked");
    let stale = PlayerStatus {
        position: Duration::from_secs(30),
        ..playing
    };
    mpris.update(Some(&track), &stale, 0.25, false, false);
    let sig = block_on(seeked.next()).expect("expected Seeked for the commanded position");
    let pos: i64 = sig.body().deserialize().unwrap();
    assert_eq!(pos, 80_000_000, "stale poll must not Seeked back to {pos}");
    let live: i64 = block_on(player_proxy.get_property("Position")).unwrap();
    assert!(
        (79_000_000..85_000_000).contains(&live),
        "Position rewound to {live}"
    );
}

#[test]
#[ignore = "requires a D-Bus session bus; run with `dbus-run-session -- cargo test -p lyra-mpris -- --include-ignored`"]
fn dbus_lyra_control_interface_roundtrip() {
    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    let mpris = Mpris::start(move |cmd| {
        let _ = tx.send(cmd);
    })
    .expect("failed to register MPRIS service on session bus");

    let track = sample_track();
    let mut next_track = sample_track();
    next_track.id = "987654321".to_string();
    next_track.title = "Solo".to_string();
    next_track.duration_ms = 257_000;

    let status = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(45),
        duration: Duration::from_millis(track.duration_ms),
        disconnected_output: None,
        quality: Some(StreamQuality {
            codec: "alac".to_string(),
            sample_rate: Some(192_000),
            bit_depth: Some(24),
            bitrate_kbps: None,
            channels: Some(2),
            spatial: false,
        }),
        track_id: Some(track.id.clone()),
        ..Default::default()
    };

    mpris.update(Some(&track), &status, 0.80, true, false);

    let client = block_on(Connection::session()).expect("failed to connect client to session bus");
    let control_proxy = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface(CONTROL_INTERFACE)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("failed to construct control proxy");

    // Backwards-compatible fallback before update_control() is ever called.
    let initial_queue_json: String = block_on(control_proxy.call("QueueJson", &())).unwrap();
    let initial_queue: Vec<QueueEntry> = serde_json::from_str(&initial_queue_json).unwrap();
    assert_eq!(initial_queue.len(), 1);
    assert_eq!(initial_queue[0].id, "1440935467");
    assert!(initial_queue[0].current);

    // Populate shuffle/repeat + full queue snapshot via update_control().
    mpris.update_control(true, RepeatMode::All, Some(&track), &[&next_track]);

    let status_json: String = block_on(control_proxy.call("StatusJson", &())).unwrap();
    let parsed: ControlStatus = serde_json::from_str(&status_json).unwrap();
    assert_eq!(parsed.state, "Playing");
    assert_eq!(parsed.track_id.as_deref(), Some("1440935467"));
    assert_eq!(parsed.title.as_deref(), Some("Nights"));
    assert_eq!(parsed.artist.as_deref(), Some("Frank Ocean"));
    assert_eq!(parsed.album.as_deref(), Some("Blonde"));
    assert!(
        (45_000..50_000).contains(&parsed.position_ms),
        "unexpected live position_ms: {}",
        parsed.position_ms
    );
    assert_eq!(parsed.duration_ms, 215_000);
    assert!((parsed.volume - 0.80).abs() < 1e-6);
    assert!(parsed.shuffle);
    assert_eq!(parsed.repeat, RepeatMode::All);
    assert!(parsed.can_next);
    assert!(!parsed.can_prev);
    let q = parsed.quality.expect("expected quality snapshot");
    assert_eq!(q.label, "24-bit/192 kHz ALAC");
    assert_eq!(q.codec, "alac");
    assert_eq!(q.sample_rate, Some(192_000));
    assert_eq!(q.bit_depth, Some(24));
    assert_eq!(q.channels, Some(2));
    assert!(!q.spatial);

    let queue_json: String = block_on(control_proxy.call("QueueJson", &())).unwrap();
    let queue: Vec<QueueEntry> = serde_json::from_str(&queue_json).unwrap();
    assert_eq!(queue.len(), 2);
    assert_eq!(queue[0].id, "1440935467");
    assert_eq!(queue[0].title, "Nights");
    assert!(queue[0].current);
    assert_eq!(queue[1].id, "987654321");
    assert_eq!(queue[1].title, "Solo");
    assert_eq!(queue[1].duration_ms, 257_000);
    assert!(!queue[1].current);

    // PlayTrack delivers Command::PlayTrack and rejects empty track ids.
    block_on(control_proxy.call::<_, _, ()>("PlayTrack", &("987654321",))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::PlayTrack("987654321".to_string()));
    assert!(block_on(control_proxy.call::<_, _, ()>("PlayTrack", &("   ",))).is_err());

    // PlayTracks delivers Command::PlayTracks with full queue and start index, and rejects invalid args.
    block_on(
        control_proxy.call::<_, _, ()>("PlayTracks", &(vec![" 1440935467 ", "987654321"], 1u32)),
    )
    .unwrap();
    assert_eq!(
        recv_cmd(&rx),
        Command::PlayTracks {
            track_ids: vec!["1440935467".to_string(), "987654321".to_string()],
            start: 1,
        }
    );
    assert!(
        block_on(control_proxy.call::<_, _, ()>("PlayTracks", &(Vec::<String>::new(), 0u32)))
            .is_err()
    );
    assert!(
        block_on(control_proxy.call::<_, _, ()>("PlayTracks", &(vec!["1440935467", "  "], 0u32)))
            .is_err()
    );
    assert!(
        block_on(control_proxy.call::<_, _, ()>("PlayTracks", &(vec!["1440935467"], 1u32)))
            .is_err()
    );

    // SetVolume delivers Command::SetVolume and clamps to [0.0, 1.0].
    block_on(control_proxy.call::<_, _, ()>("SetVolume", &(0.35f64,))).unwrap();
    assert_eq!(recv_cmd(&rx), Command::SetVolume(0.35));
    let updated_json: String = block_on(control_proxy.call("StatusJson", &())).unwrap();
    let updated: ControlStatus = serde_json::from_str(&updated_json).unwrap();
    assert!((updated.volume - 0.35).abs() < 1e-6);
}

#[test]
fn start_without_session_bus_returns_error_and_never_panics() {
    if std::env::var_os("LYRA_MPRIS_VERIFY_NO_BUS").is_some() {
        let err = Mpris::start(|_| {}).expect_err("expected bus error when no session bus exists");
        assert!(!err.to_string().is_empty());
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "start_without_session_bus_returns_error_and_never_panics",
            "--nocapture",
        ])
        .env("LYRA_MPRIS_VERIFY_NO_BUS", "1")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            "unix:path=/nonexistent/lyra-mpris-no-bus",
        )
        .output()
        .expect("spawn no-bus child test");
    assert!(
        out.status.success(),
        "no-bus child failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn idle_service_remains_reachable_after_start_returns() {
    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    // The application starts MPRIS on a worker and transfers the handle to
    // the UI thread. The creating worker must be able to exit while the
    // connection remains active.
    let mpris = std::thread::spawn(move || {
        Mpris::start(move |cmd| {
            let _ = tx.send(cmd);
        })
        .expect("register MPRIS")
    })
    .join()
    .expect("MPRIS start worker did not panic");
    // Do not call update, which would temporarily drive the runtime and hide a
    // stalled server. A different thread owns the client's runtime.
    let client = std::thread::spawn(|| {
        block_on(async {
            let conn = zbus::connection::Builder::session()
                .method_timeout(Duration::from_secs(2))
                .build()
                .await?;
            let proxy = Proxy::new(
                &conn,
                BUS_NAME,
                OBJECT_PATH,
                "org.mpris.MediaPlayer2.Player",
            )
            .await?;
            proxy.call::<_, _, ()>("PlayPause", &()).await?;
            zbus::Result::Ok(())
        })
    });
    assert_eq!(recv_cmd(&rx), Command::PlayPause);
    client
        .join()
        .expect("client did not panic")
        .expect("idle MPRIS responds");
    drop(mpris);
}

/// Where a command handler finds the handle of the service it was given to.
type Slot = Arc<Mutex<Option<Mpris>>>;

fn player_proxy(client: &Connection) -> Proxy<'static> {
    block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.mpris.MediaPlayer2.Player")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("player proxy")
}

fn client() -> Connection {
    block_on(
        zbus::connection::Builder::session()
            .method_timeout(Duration::from_secs(2))
            .build(),
    )
    .expect("client bus")
}

/// The handler's thread has ended once the handler, and the sender in it, is dropped.
fn assert_handler_dropped<T>(alive: &mpsc::Receiver<T>) {
    assert!(
        matches!(
            alive.recv_timeout(Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ),
        "the command thread is still running"
    );
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn command_handler_can_update_the_service() {
    let _bus = bus_lock();
    let playing = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(30),
        duration: Duration::from_secs(215),
        ..Default::default()
    };
    let slot = Slot::default();
    let (done, handled) = mpsc::channel();
    let mpris = {
        let slot = Arc::clone(&slot);
        Mpris::start(move |cmd| {
            let mpris = slot.lock().unwrap().clone().expect("handle is set");
            let track = sample_track();
            let volume = match &cmd {
                Command::SetVolume(volume) => *volume,
                _ => 0.5,
            };
            mpris.update(Some(&track), &playing, volume, true, false);
            mpris.update_control(true, RepeatMode::All, Some(&track), &[]);
            done.send(cmd).unwrap();
        })
        .expect("register MPRIS")
    };
    *slot.lock().unwrap() = Some(mpris);

    let client = client();
    let player = player_proxy(&client);
    let properties = block_on(Proxy::new(
        &client,
        BUS_NAME,
        OBJECT_PATH,
        "org.freedesktop.DBus.Properties",
    ))
    .expect("properties proxy");
    let mut signals =
        block_on(properties.receive_signal("PropertiesChanged")).expect("subscribe to changes");

    block_on(player.call::<_, _, ()>("PlayPause", &())).expect("PlayPause returns");
    assert_eq!(recv_cmd(&handled), Command::PlayPause);
    let mut changed: HashMap<String, OwnedVariant> = HashMap::new();
    // One signal is from update(), the other from update_control().
    for _ in 0..2 {
        let signal = block_on(signals.next()).expect("PropertiesChanged");
        let (_, values, _): (String, HashMap<String, OwnedVariant>, Vec<String>) =
            signal.body().deserialize().unwrap();
        changed.extend(values);
    }
    assert_eq!(
        String::try_from(changed["PlaybackStatus"].try_clone().unwrap()).unwrap(),
        "Playing"
    );
    assert!(bool::try_from(&changed["Shuffle"]).unwrap());
    assert_eq!(
        String::try_from(changed["LoopStatus"].try_clone().unwrap()).unwrap(),
        "Playlist"
    );

    block_on(player.set_property("Volume", 0.25f64)).expect("Volume is set");
    block_on(player.call::<_, _, ()>("Seek", &(5_000_000i64,))).expect("Seek returns");
    block_on(player.call::<_, _, ()>("Next", &())).expect("Next returns");
    assert_eq!(recv_cmd(&handled), Command::SetVolume(0.25));
    assert_eq!(recv_cmd(&handled), Command::Seek(5_000_000));
    assert_eq!(recv_cmd(&handled), Command::Next);
    let control = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface(CONTROL_INTERFACE)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("control proxy");
    // Pipelined Properties.Set + direct control call while on_command calls update/update_control.
    let (set_res, ctrl_res) = block_on(futures_lite::future::zip(
        properties.call::<_, _, ()>(
            "Set",
            &(
                "org.mpris.MediaPlayer2.Player",
                "Volume",
                Variant::from(0.30f64),
            ),
        ),
        control.call::<_, _, ()>("SetVolume", &(0.70f64,)),
    ));
    set_res.expect("pipelined Properties.Set returns");
    ctrl_res.expect("pipelined LyraControl.SetVolume returns");
    assert_eq!(recv_cmd(&handled), Command::SetVolume(0.30));
    assert_eq!(recv_cmd(&handled), Command::SetVolume(0.70));
    assert!(
        (block_on(player.get_property::<f64>("Volume")).unwrap() - 0.70).abs() < 1e-6,
        "final Volume readback should reflect LyraControl.SetVolume"
    );
    assert_eq!(
        block_on(player.get_property::<String>("PlaybackStatus")).unwrap(),
        "Playing"
    );

    drop(slot.lock().unwrap().take());
    assert_handler_dropped(&handled);
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn command_handler_can_drop_the_last_handle() {
    let _bus = bus_lock();
    let slot = Slot::default();
    let (alive, handler) = mpsc::channel::<()>();
    let mpris = {
        let slot = Arc::clone(&slot);
        Mpris::start(move |_| {
            let _alive = &alive;
            drop(slot.lock().unwrap().take());
        })
        .expect("register MPRIS")
    };
    *slot.lock().unwrap() = Some(mpris);

    let client = client();
    block_on(player_proxy(&client).call_noreply("Stop", &())).unwrap();
    assert_handler_dropped(&handler);
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn dropping_the_last_handle_does_not_wait_for_the_handler() {
    let _bus = bus_lock();
    let slot = Slot::default();
    let (alive, handler) = mpsc::channel::<()>();
    let (entered, waiting) = mpsc::channel();
    let mpris = {
        let slot = Arc::clone(&slot);
        Mpris::start(move |cmd| {
            let _alive = &alive;
            entered.send(cmd).unwrap();
            drop(slot.lock().unwrap());
        })
        .expect("register MPRIS")
    };

    // The handler waits for this lock while the handle is dropped under it.
    let held = slot.lock().unwrap();
    let client = client();
    block_on(player_proxy(&client).call_noreply("Stop", &())).unwrap();
    assert_eq!(recv_cmd(&waiting), Command::Stop);
    let (dropped, done) = mpsc::channel();
    std::thread::spawn(move || {
        drop(mpris);
        dropped.send(()).unwrap();
    });
    done.recv_timeout(Duration::from_secs(2))
        .expect("the drop does not wait for the handler");
    drop(held);
    assert_handler_dropped(&handler);
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn pipelined_seek_and_next_preserve_order_during_concurrent_updates() {
    const PAIRS: usize = 250;

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }

    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    let mpris = Mpris::start(move |cmd| {
        let _ = tx.send(cmd);
    })
    .expect("register MPRIS");

    let track = sample_track();
    let playing = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(100),
        duration: Duration::from_millis(track.duration_ms),
        ..Default::default()
    };
    mpris.update(Some(&track), &playing, 0.5, true, false);

    let running = Arc::new(AtomicBool::new(true));
    let _stop = StopOnDrop(Arc::clone(&running));
    let (started_tx, started_rx) = mpsc::channel();
    let updater = {
        let mpris = mpris.clone();
        let running = Arc::clone(&running);
        let track = track.clone();
        std::thread::spawn(move || {
            let mut can_prev = true;
            mpris.update(Some(&track), &playing, 0.5, true, can_prev);
            let _ = started_tx.send(());
            while running.load(Ordering::Relaxed) {
                // Flipping `can_prev` forces every tick to emit PropertiesChanged
                // under `emit_lock`, contending with async Seek calls.
                can_prev = !can_prev;
                mpris.update(Some(&track), &playing, 0.5, true, can_prev);
            }
        })
    };
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("updater thread started");

    let client = client();
    let player = player_proxy(&client);
    let mut expected = Vec::with_capacity(PAIRS * 2);
    block_on(async {
        for i in 0..PAIRS {
            let step = i64::try_from(i + 1).unwrap();
            let offset = if i % 2 == 0 { step } else { -step };
            expected.push(Command::Seek(offset));
            expected.push(Command::Next);
            player
                .call_noreply("Seek", &(offset,))
                .await
                .expect("pipeline Seek");
            player
                .call_noreply("Next", &())
                .await
                .expect("pipeline Next");
        }
    });

    let mut received = Vec::with_capacity(expected.len());
    let mut recv_err = None;
    for _ in 0..expected.len() {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(cmd) => received.push(cmd),
            Err(err) => {
                recv_err = Some(err);
                break;
            }
        }
    }

    running.store(false, Ordering::Relaxed);
    updater.join().expect("updater thread did not panic");
    if let Some(err) = recv_err {
        panic!(
            "timed out waiting for pipelined command after {}/{}: {err}",
            received.len(),
            expected.len()
        );
    }

    assert_eq!(
        received, expected,
        "pipelined Seek/Next commands were delivered out of order"
    );
}

fn recv_all_commands(rx: &mpsc::Receiver<Command>, count: usize) -> Vec<Command> {
    let mut received = Vec::with_capacity(count);
    for _ in 0..count {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(cmd) => received.push(cmd),
            Err(err) => panic!(
                "timed out waiting for pipelined command after {}/{count}: {err}",
                received.len()
            ),
        }
    }
    received
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn pipelined_properties_set_and_direct_calls_preserve_order() {
    const PAIRS: usize = 250;
    const MIXED_ROUNDS: usize = 100;
    const PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";

    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }

    let _bus = bus_lock();
    let (tx, rx) = mpsc::channel();
    let mpris = Mpris::start(move |cmd| {
        let _ = tx.send(cmd);
    })
    .expect("register MPRIS");

    let track = sample_track();
    let playing = PlayerStatus {
        state: PlayerState::Playing,
        position: Duration::from_secs(100),
        duration: Duration::from_millis(track.duration_ms),
        ..Default::default()
    };
    mpris.update(Some(&track), &playing, 0.5, true, false);

    let client = client();
    let root = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.mpris.MediaPlayer2")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("root proxy");
    let player = player_proxy(&client);
    let control = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface(CONTROL_INTERFACE)
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("control proxy");
    let properties = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.freedesktop.DBus.Properties")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("properties proxy");

    // 1. Idle: Properties.Set(Volume, 0.25) pipelined before LyraControl.SetVolume(0.75).
    let mut expected = Vec::with_capacity(PAIRS * 2);
    block_on(async {
        for _ in 0..PAIRS {
            expected.push(Command::SetVolume(0.25));
            expected.push(Command::SetVolume(0.75));
            properties
                .call_noreply("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.25f64)))
                .await
                .expect("pipeline Properties.Set(Volume)");
            control
                .call_noreply("SetVolume", &(0.75f64,))
                .await
                .expect("pipeline LyraControl.SetVolume");
        }
    });
    assert_eq!(
        recv_all_commands(&rx, expected.len()),
        expected,
        "idle pipelined Properties.Set(Volume) / LyraControl.SetVolume reversed"
    );
    let vol: f64 = block_on(player.get_property("Volume")).expect("read Volume");
    assert!(
        (vol - 0.75).abs() < 1e-6,
        "idle final Volume readback was {vol}, expected 0.75"
    );
    let status_json: String = block_on(control.call("StatusJson", &())).expect("StatusJson");
    let status: ControlStatus = serde_json::from_str(&status_json).unwrap();
    assert!(
        (status.volume - 0.75).abs() < 1e-6,
        "idle StatusJson volume was {}, expected 0.75",
        status.volume
    );

    // 2. Idle: consecutive Properties.Set(Volume, ...) calls stay in arrival order.
    let mut expected = Vec::with_capacity(MIXED_ROUNDS * 2);
    block_on(async {
        for _ in 0..MIXED_ROUNDS {
            expected.push(Command::SetVolume(0.20));
            expected.push(Command::SetVolume(0.80));
            properties
                .call_noreply("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.20f64)))
                .await
                .expect("pipeline first Properties.Set(Volume)");
            properties
                .call_noreply("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.80f64)))
                .await
                .expect("pipeline second Properties.Set(Volume)");
        }
    });
    assert_eq!(
        recv_all_commands(&rx, expected.len()),
        expected,
        "pipelined Properties.Set(Volume) pairs reversed"
    );
    let vol: f64 = block_on(player.get_property("Volume")).expect("read Volume");
    assert!(
        (vol - 0.80).abs() < 1e-6,
        "final Volume readback after Properties.Set pairs was {vol}, expected 0.80"
    );

    // 3. Idle: Properties.Set(Shuffle/LoopStatus/Volume) pipelined with Player & Root commands.
    let mut expected = Vec::with_capacity(MIXED_ROUNDS * 6);
    block_on(async {
        for i in 0..MIXED_ROUNDS {
            let shuffle = i % 2 == 0;
            let (loop_str, repeat) = if i % 2 == 0 {
                ("Playlist", RepeatMode::All)
            } else {
                ("Track", RepeatMode::One)
            };
            let step = i64::try_from(i + 1).unwrap();
            let offset = if i % 2 == 0 { step } else { -step };
            expected.push(Command::SetShuffle(shuffle));
            expected.push(Command::SetRepeat(repeat));
            expected.push(Command::SetVolume(0.40));
            expected.push(Command::Seek(offset));
            expected.push(Command::Next);
            expected.push(Command::Raise);
            properties
                .call_noreply(
                    "Set",
                    &(PLAYER_INTERFACE, "Shuffle", Variant::from(shuffle)),
                )
                .await
                .expect("pipeline Shuffle");
            properties
                .call_noreply(
                    "Set",
                    &(PLAYER_INTERFACE, "LoopStatus", Variant::from(loop_str)),
                )
                .await
                .expect("pipeline LoopStatus");
            properties
                .call_noreply("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.40f64)))
                .await
                .expect("pipeline Volume");
            player
                .call_noreply("Seek", &(offset,))
                .await
                .expect("pipeline Seek");
            player
                .call_noreply("Next", &())
                .await
                .expect("pipeline Next");
            root.call_noreply("Raise", &())
                .await
                .expect("pipeline Raise");
        }
    });
    assert_eq!(
        recv_all_commands(&rx, expected.len()),
        expected,
        "pipelined Properties.Set / Player / Root commands reversed"
    );
    let last_even = (MIXED_ROUNDS - 1).is_multiple_of(2);
    assert_eq!(
        block_on(player.get_property::<bool>("Shuffle")).unwrap(),
        last_even
    );
    assert_eq!(
        block_on(player.get_property::<String>("LoopStatus")).unwrap(),
        if last_even { "Playlist" } else { "Track" }
    );
    let vol: f64 = block_on(player.get_property("Volume")).expect("read Volume");
    assert!((vol - 0.40).abs() < 1e-6, "unexpected Volume {vol}");

    // 4. Under concurrent update() load contending on `emit_lock`.
    let running = Arc::new(AtomicBool::new(true));
    let _stop = StopOnDrop(Arc::clone(&running));
    let (started_tx, started_rx) = mpsc::channel();
    let updater = {
        let mpris = mpris.clone();
        let running = Arc::clone(&running);
        let track = track.clone();
        std::thread::spawn(move || {
            let mut can_prev = true;
            mpris.update(Some(&track), &playing, 0.5, true, can_prev);
            let _ = started_tx.send(());
            while running.load(Ordering::Relaxed) {
                // Flipping `can_prev` forces every tick to emit PropertiesChanged
                // under `emit_lock`, contending with async Properties.Set(Volume).
                can_prev = !can_prev;
                mpris.update(Some(&track), &playing, 0.5, true, can_prev);
            }
        })
    };
    started_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("updater thread started");

    let mut expected = Vec::with_capacity(PAIRS * 2);
    block_on(async {
        for _ in 0..PAIRS {
            expected.push(Command::SetVolume(0.25));
            expected.push(Command::SetVolume(0.75));
            properties
                .call_noreply("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.25f64)))
                .await
                .expect("pipeline Properties.Set(Volume)");
            control
                .call_noreply("SetVolume", &(0.75f64,))
                .await
                .expect("pipeline LyraControl.SetVolume");
        }
    });

    let mut received = Vec::with_capacity(expected.len());
    let mut recv_err = None;
    for _ in 0..expected.len() {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(cmd) => received.push(cmd),
            Err(err) => {
                recv_err = Some(err);
                break;
            }
        }
    }
    let vol_during_updates: f64 = block_on(player.get_property("Volume")).expect("read Volume");

    running.store(false, Ordering::Relaxed);
    updater.join().expect("updater thread did not panic");
    if let Some(err) = recv_err {
        panic!(
            "timed out waiting for pipelined command after {}/{}: {err}",
            received.len(),
            expected.len()
        );
    }

    assert_eq!(
        received, expected,
        "concurrent pipelined Properties.Set(Volume) / LyraControl.SetVolume reversed"
    );
    assert!(
        (vol_during_updates - 0.75).abs() < 1e-6,
        "final Volume readback during concurrent updates was {vol_during_updates}, expected 0.75"
    );

    // 5. Pipelined reply-expecting Properties.Set(Volume, 0.25) + LyraControl.SetVolume(0.75).
    for _ in 0..50 {
        let (set_res, ctrl_res) = block_on(futures_lite::future::zip(
            properties
                .call::<_, _, ()>("Set", &(PLAYER_INTERFACE, "Volume", Variant::from(0.25f64))),
            control.call::<_, _, ()>("SetVolume", &(0.75f64,)),
        ));
        set_res.expect("reply-expecting Properties.Set(Volume)");
        ctrl_res.expect("reply-expecting LyraControl.SetVolume");
        assert_eq!(
            recv_all_commands(&rx, 2),
            vec![Command::SetVolume(0.25), Command::SetVolume(0.75)],
            "reply-expecting pipelined Properties.Set(Volume) / LyraControl.SetVolume reversed"
        );
    }
    let final_vol: f64 = block_on(player.get_property("Volume")).expect("read final Volume");
    assert!(
        (final_vol - 0.75).abs() < 1e-6,
        "final Volume after reply-expecting pairs was {final_vol}, expected 0.75"
    );
}

#[test]
#[ignore = "requires a D-Bus session bus; run with dbus-run-session"]
fn standard_properties_errors_get_all_and_introspection_work() {
    let _bus = bus_lock();
    let mpris = Mpris::start(|_| {}).expect("register MPRIS");
    let client = client();

    let properties = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.freedesktop.DBus.Properties")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("properties proxy");
    let introspectable = block_on(
        zbus::proxy::Builder::<Proxy<'_>>::new(&client)
            .destination(BUS_NAME)
            .path(OBJECT_PATH)
            .interface("org.freedesktop.DBus.Introspectable")
            .cache_properties(CacheProperties::No)
            .build(),
    )
    .expect("introspectable proxy");

    // GetAll across application and standard interfaces.
    let root_props: HashMap<String, OwnedVariant> =
        block_on(properties.call("GetAll", &("org.mpris.MediaPlayer2",))).unwrap();
    assert_eq!(
        String::try_from(root_props["Identity"].try_clone().unwrap()).unwrap(),
        "Lirel"
    );
    let player_props: HashMap<String, OwnedVariant> =
        block_on(properties.call("GetAll", &("org.mpris.MediaPlayer2.Player",))).unwrap();
    assert!(player_props.contains_key("Volume"));
    assert!(player_props.contains_key("PlaybackStatus"));
    let control_props: HashMap<String, OwnedVariant> =
        block_on(properties.call("GetAll", &(CONTROL_INTERFACE,))).unwrap();
    assert!(control_props.is_empty());
    let self_props: HashMap<String, OwnedVariant> =
        block_on(properties.call("GetAll", &("org.freedesktop.DBus.Properties",))).unwrap();
    assert!(self_props.is_empty());

    // Unknown interface, unknown/read-only property, and invalid setter arguments.
    assert!(
        block_on(properties.call::<_, _, OwnedVariant>("Get", &("org.example.Missing", "Volume")))
            .is_err()
    );
    assert!(
        block_on(
            properties
                .call::<_, _, HashMap<String, OwnedVariant>>("GetAll", &("org.example.Missing",))
        )
        .is_err()
    );
    assert!(
        block_on(properties.call::<_, _, ()>(
            "Set",
            &(
                "org.freedesktop.DBus.Properties",
                "Missing",
                Variant::from(1u32),
            ),
        ))
        .is_err()
    );
    assert!(
        block_on(properties.call::<_, _, ()>(
            "Set",
            &(
                "org.mpris.MediaPlayer2.Player",
                "PlaybackStatus",
                Variant::from("Playing"),
            ),
        ))
        .is_err()
    );
    assert!(
        block_on(properties.call::<_, _, ()>(
            "Set",
            &(
                "org.mpris.MediaPlayer2.Player",
                "Volume",
                Variant::from(f64::NAN),
            ),
        ))
        .is_err()
    );
    assert!(
        block_on(properties.call::<_, _, ()>(
            "Set",
            &(
                "org.mpris.MediaPlayer2.Player",
                "Volume",
                Variant::from("not-a-number"),
            ),
        ))
        .is_err()
    );

    // Introspection XML still advertises org.freedesktop.DBus.Properties cleanly.
    let xml: String = block_on(introspectable.call("Introspect", &())).unwrap();
    assert!(xml.contains(r#"<interface name="org.freedesktop.DBus.Properties">"#));
    assert!(xml.contains(r#"<method name="Get">"#));
    assert!(xml.contains(r#"<method name="Set">"#));
    assert!(xml.contains(r#"<method name="GetAll">"#));
    assert!(xml.contains(r#"<signal name="PropertiesChanged">"#));

    drop(mpris);
}
