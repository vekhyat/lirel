//! Desktop notifications on track change (`org.freedesktop.Notifications` over D-Bus on Linux,
//! toasts on Windows)
//! and window-title formatting.
//!
//! Notifications are off by default, suppressed whenever Lyra's window is focused or running
//! headless, and reuse the previous notification id so skipping tracks updates in place rather
//! than stacking popups.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::Mutex;
use std::sync::atomic::AtomicU32;
#[cfg(any(target_os = "linux", windows))]
use std::sync::atomic::Ordering;

use lyra_core::Track;

use crate::backend::Backend;

/// Square artwork size sent in the `image-data` notification hint.
#[cfg(target_os = "linux")]
const ART_SIDE: u32 = 128;

/// Payload prepared on the UI thread and delivered off-thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackNotice {
    pub title: String,
    pub body: String,
    pub art_url: Option<String>,
}

const TRACK_SEPARATOR: &str = " · ";

/// Formats the window title for the currently loaded track (`"Song · Artist"` or `"Lirel"`).
pub fn format_window_title(track: Option<&Track>) -> String {
    let Some(tr) = track else {
        return "Lirel".into();
    };
    let title = tr.title.trim();
    if title.is_empty() {
        return "Lirel".into();
    }
    let artist = tr.artist.trim();
    if artist.is_empty() {
        title.to_string()
    } else {
        format!("{title}{TRACK_SEPARATOR}{artist}")
    }
}

/// Zero-allocation check whether `current` already equals `format_window_title(track)`.
pub fn window_title_matches(current: &str, track: Option<&Track>) -> bool {
    let Some(tr) = track else {
        return current == "Lirel";
    };
    let title = tr.title.trim();
    if title.is_empty() {
        return current == "Lirel";
    }
    let artist = tr.artist.trim();
    if artist.is_empty() {
        current == title
    } else {
        current
            .strip_prefix(title)
            .and_then(|rest| rest.strip_prefix(TRACK_SEPARATOR))
            == Some(artist)
    }
}

/// Builds the notification summary, body, and artwork URL for `track`.
pub fn notice_for(track: &Track) -> TrackNotice {
    let title = track.title.trim().to_string();
    let artist = track.artist.trim();
    let album = track.album.trim();
    let body = match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist}{TRACK_SEPARATOR}{album}"),
        (false, true) => artist.to_string(),
        (true, false) => album.to_string(),
        (true, true) => String::new(),
    };
    let art_url = track.artwork.as_ref().map(|a| a.url(crate::art::SMALL));
    TrackNotice {
        title,
        body,
        art_url,
    }
}

/// Pure gate deciding whether a track transition should dispatch a desktop notification.
pub fn should_notify(
    enabled: bool,
    window_focused: bool,
    headless_sync: bool,
    last_track_id: Option<&str>,
    track: &Track,
) -> bool {
    enabled
        && !window_focused
        && !headless_sync
        && !track.title.trim().is_empty()
        && (track.id.is_empty() || last_track_id != Some(track.id.as_str()))
}

/// Manages track-change desktop notifications, replacing the previous popup on subsequent tracks.
#[derive(Default)]
pub struct Notifier {
    /// Counts the songs. One whose cover loads slowly must not cover up a newer one.
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    latest: Arc<AtomicU32>,
    #[cfg(target_os = "linux")]
    desktop: Arc<Mutex<Desktop>>,
}

impl Notifier {
    pub fn send(&self, be: &Backend, notice: TrackNotice) {
        #[cfg(any(target_os = "linux", windows))]
        let is_latest = {
            let latest = Arc::clone(&self.latest);
            let song = latest.fetch_add(1, Ordering::Relaxed) + 1;
            move || latest.load(Ordering::Relaxed) == song
        };
        #[cfg(target_os = "linux")]
        {
            let be = be.clone();
            let desktop = Arc::clone(&self.desktop);
            if let Err(e) = rune::task::spawn("notify", move || {
                if let Err(err) = send_freedesktop(&be, &desktop, &notice, is_latest) {
                    log::debug!("desktop notification unavailable: {err}");
                }
            }) {
                log::warn!("could not spawn notification worker: {e}");
            }
        }
        #[cfg(windows)]
        {
            let be = be.clone();
            if let Err(e) = rune::task::spawn("notify", move || post_toast(&be, notice, is_latest))
            {
                log::warn!("could not spawn notification worker: {e}");
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = (be, notice);
        }
    }
}

/// Tells Windows who Lyra is: the name and icon on its notifications and media controls, and
/// what groups its windows on the taskbar. Call before a window opens.
#[cfg(windows)]
pub fn register() {
    let mut identity = rune_notify::Identity::new("dev.lyra.apple-music", "Lirel");
    let icon = std::env::current_exe().map(|exe| exe.with_file_name("lyra.ico"));
    if let Some(icon) = icon.ok().filter(|i| i.is_file()) {
        identity = identity.icon(icon);
    }
    if let Err(e) = rune_notify::register(&identity) {
        log::warn!("notifications are unavailable: {e}");
    }
}

#[cfg(windows)]
fn post_toast(be: &Backend, notice: TrackNotice, is_latest: impl Fn() -> bool) {
    // One id for all songs: a new one takes the place of the last.
    let mut toast = rune_notify::Notification::new("track", notice.title).body(notice.body);
    if let Some(url) = &notice.art_url
        && let Ok(cover) = be.catalog.image(url)
    {
        toast = toast.avatar(rune_notify::NotificationImage::jpeg(cover));
    }
    // Another song may have started while the cover loaded.
    if is_latest() && !rune_notify::post(&toast) {
        log::debug!("Windows took no notification");
    }
}

/// The notification on screen, to replace it with the next.
///
/// An id means something only to the notification service that gave it out. To the one that takes
/// over after a restart, the same id can be another app's notification.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Shown(Option<(String, u32)>);

#[cfg(target_os = "linux")]
impl Shown {
    /// The id to replace on the service at bus address `owner`, or 0 for a new notification.
    fn replaces_id(&self, owner: Option<&str>) -> u32 {
        match &self.0 {
            Some((from, id)) if owner == Some(from.as_str()) => *id,
            _ => 0,
        }
    }

    fn set(&mut self, owner: String, id: u32) {
        self.0 = Some((owner, id));
    }
}

/// The session bus and what is shown over it. They are reset together: a new bus can give an old
/// address to another service.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Desktop {
    bus: Option<zbus::Connection>,
    shown: Shown,
}

#[cfg(target_os = "linux")]
impl Desktop {
    const SERVICE: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";

    fn bus(&mut self) -> zbus::Result<zbus::Connection> {
        if let Some(bus) = &self.bus {
            return Ok(bus.clone());
        }
        let bus = zbus::block_on(zbus::Connection::session())?;
        Ok(self.bus.insert(bus).clone())
    }

    /// Shows `notice` in place of the last one. After an error the next one starts over with a
    /// new connection and a new notification.
    fn show(
        &mut self,
        notice: &TrackNotice,
        hints: HashMap<&str, zbus::Variant<'_>>,
    ) -> zbus::Result<()> {
        let result = self.try_show(notice, hints);
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn try_show(
        &mut self,
        notice: &TrackNotice,
        hints: HashMap<&str, zbus::Variant<'_>>,
    ) -> zbus::Result<()> {
        use zbus::{block_on, fdo, names::BusName};

        let bus = self.bus()?;
        let owner = block_on(async {
            fdo::DBusProxy::new(&bus)
                .await?
                .get_name_owner(BusName::try_from(Self::SERVICE)?)
                .await
        });
        let owner = match owner {
            Ok(owner) => Some(owner.to_string()),
            // Not running yet. The bus starts it for the first call to its name.
            Err(fdo::Error::NameHasNoOwner(_)) => None,
            Err(e) => return Err(e.into()),
        };
        let replaces_id = self.shown.replaces_id(owner.as_deref());
        // By address, so that a service that takes over right now can't get the old one's id.
        let service = owner.as_deref().unwrap_or(Self::SERVICE);

        // Desktops that draw markup in the text would read a name like "Simon & Garfunkel" as such.
        let markup = block_on(bus.call_method(
            Some(service),
            Self::PATH,
            Some(Self::SERVICE),
            "GetCapabilities",
            &(),
        ))
        .and_then(|reply| reply.body().deserialize::<Vec<String>>())
        .is_ok_and(|all| all.iter().any(|one| one == "body-markup"));
        let body = if markup {
            escape_markup(&notice.body)
        } else {
            notice.body.clone()
        };
        let actions: Vec<&str> = Vec::new();
        let reply = block_on(bus.call_method(
            Some(service),
            Self::PATH,
            Some(Self::SERVICE),
            "Notify",
            &(
                "Lirel",
                replaces_id,
                lyra_core::DESKTOP_ID,
                notice.title.as_str(),
                body.as_str(),
                actions,
                hints,
                4000i32,
            ),
        ))?;
        let id = reply.body().deserialize::<u32>()?;
        // The bus fills in the sender, also where this call started the service.
        if let Some(from) = reply.header().sender() {
            self.shown.set(from.to_string(), id);
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn send_freedesktop(
    be: &Backend,
    desktop: &Mutex<Desktop>,
    notice: &TrackNotice,
    is_latest: impl Fn() -> bool,
) -> zbus::Result<()> {
    let desktop = || desktop.lock().unwrap_or_else(|e| e.into_inner());
    // Without a bus there is no need for the cover.
    drop(desktop().bus()?);

    let mut hints: HashMap<&str, zbus::Variant<'_>> = HashMap::new();
    hints.insert("desktop-entry", lyra_core::DESKTOP_ID.into());
    hints.insert("category", "x-gnome.music".into());
    hints.insert("transient", true.into());
    if let Some(url) = &notice.art_url
        && let Ok(bytes) = be.catalog.image(url)
        && let Ok(rgba) =
            rune::image::raster_rgba_cover(&bytes, ART_SIDE, rune::image::ImageLimits::default())
    {
        hints.insert("image-data", image_data(rgba)?);
    }

    // One at a time from here: the next song's has to see this one's id to replace it.
    let mut desktop = desktop();
    if !is_latest() {
        return Ok(());
    }
    desktop.show(notice, hints)
}

#[cfg(target_os = "linux")]
fn image_data(rgba: Vec<u8>) -> zbus::Result<zbus::Variant<'static>> {
    let side = ART_SIDE as i32;
    // Freedesktop `image-data` signature `(iiibiiay)`:
    // width, height, rowstride, has_alpha, bits_per_sample, channels, data.
    Ok(zbus::Variant::from(
        zbus::wire::StructureBuilder::new()
            .add_field(side)
            .add_field(side)
            .add_field(side * 4)
            .add_field(true)
            .add_field(8i32)
            .add_field(4i32)
            .add_field(rgba)
            .build()?,
    ))
}

#[cfg(any(target_os = "linux", test))]
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn notification_image_data_preserves_freedesktop_wire_signature() {
        let pixels = vec![0; (super::ART_SIDE * super::ART_SIDE * 4) as usize];
        assert_eq!(
            super::image_data(pixels)
                .unwrap()
                .value_signature()
                .to_string(),
            "(iiibiiay)"
        );
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use std::collections::HashMap;
        use std::sync::mpsc;
        use std::time::Duration;

        use zbus::{Connection, block_on, connection, fdo};

        use super::super::{Desktop, Shown, TrackNotice};

        #[test]
        fn only_the_service_that_gave_an_id_gets_it_back() {
            let mut shown = Shown::default();
            assert_eq!(shown.replaces_id(Some(":1.5")), 0);

            shown.set(":1.5".into(), 7);
            assert_eq!(shown.replaces_id(Some(":1.5")), 7);
            assert_eq!(shown.replaces_id(Some(":1.9")), 0, "another service");
            assert_eq!(shown.replaces_id(None), 0, "no service is running");

            shown.set(":1.9".into(), 2);
            assert_eq!(shown.replaces_id(Some(":1.9")), 2);
            assert_eq!(shown.replaces_id(Some(":1.5")), 0);
        }

        /// Gives out `id`, or fails without one, and tells the `replaces_id` it was sent.
        struct Service {
            id: Option<u32>,
            replaced: mpsc::Sender<u32>,
        }

        #[zbus::interface(name = "org.freedesktop.Notifications")]
        impl Service {
            fn get_capabilities(&self) -> Vec<String> {
                Vec::new()
            }

            #[allow(clippy::too_many_arguments)]
            fn notify(
                &self,
                _app: &str,
                replaces_id: u32,
                _icon: &str,
                _title: &str,
                _body: &str,
                _actions: Vec<String>,
                _hints: HashMap<String, zbus::OwnedVariant>,
                _timeout: i32,
            ) -> fdo::Result<u32> {
                self.replaced.send(replaces_id).unwrap();
                self.id.ok_or_else(|| fdo::Error::Failed("no".into()))
            }
        }

        /// Takes the service's name, and waits for the one before to let go of it.
        fn serve(id: Option<u32>) -> (Connection, mpsc::Receiver<u32>) {
            let (replaced, seen) = mpsc::channel();
            let conn = block_on(async {
                connection::Builder::session()
                    .serve_at(Desktop::PATH, Service { id, replaced })
                    .name(Desktop::SERVICE)
                    .build()
                    .await
            })
            .expect("own the notification service's name");
            (conn, seen)
        }

        fn stop(service: Connection) {
            block_on(async {
                service.release_name(Desktop::SERVICE).await.unwrap();
                service.close().await.unwrap();
            });
        }

        #[test]
        #[ignore = "requires a private D-Bus session bus; run with `dbus-run-session`"]
        fn a_new_notification_service_never_gets_the_old_ones_id() {
            let notice = TrackNotice {
                title: "Nights".into(),
                body: "Frank Ocean".into(),
                art_url: None,
            };
            let mut desktop = Desktop::default();
            let replaced = |seen: &mpsc::Receiver<u32>| {
                seen.recv_timeout(Duration::from_secs(2)).expect("Notify")
            };

            let (first, seen) = serve(Some(7));
            for expected in [0, 7] {
                desktop.show(&notice, HashMap::new()).unwrap();
                assert_eq!(replaced(&seen), expected);
            }
            stop(first);

            let (second, seen) = serve(Some(9));
            for expected in [0, 9] {
                desktop.show(&notice, HashMap::new()).unwrap();
                assert_eq!(replaced(&seen), expected);
            }
            stop(second);

            // An error leaves nothing to replace, and no connection to reuse.
            let (failing, seen) = serve(None);
            desktop.show(&notice, HashMap::new()).unwrap_err();
            assert_eq!(replaced(&seen), 0);
            assert!(desktop.bus.is_none() && desktop.shown.0.is_none());
            stop(failing);

            let (last, seen) = serve(Some(3));
            desktop.show(&notice, HashMap::new()).unwrap();
            assert_eq!(replaced(&seen), 0);
            stop(last);
        }
    }

    #[test]
    fn markup_in_names_is_shown_as_text() {
        assert_eq!(super::escape_markup("A & <3"), "A &amp; &lt;3");
    }

    use lyra_core::{Artwork, Track};

    use super::{format_window_title, notice_for, should_notify, window_title_matches};
    use crate::tray::TrayState;

    fn sample_track() -> Track {
        Track {
            id: "track-42".into(),
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Hurry Up, We're Dreaming".into(),
            artwork: Some(Artwork {
                url_template: "https://example.test/{w}x{h}.jpg".into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn generated_english_display_text_has_no_em_dashes() {
        let messages: std::collections::BTreeMap<String, String> =
            serde_json::from_str(include_str!("../i18n/app/en.json")).unwrap();
        for (key, message) in messages {
            assert!(!message.contains('\u{2014}'), "{key}: {message}");
        }

        let mut track = sample_track();
        let tray = TrayState {
            title: track.title.clone(),
            artist: track.artist.clone(),
            has_track: true,
            ..Default::default()
        };
        let window_title = format_window_title(Some(&track));
        let notice = notice_for(&track);
        for displayed in [
            window_title.clone(),
            notice.title,
            notice.body,
            tray.tooltip(),
            tray.track_summary(),
        ] {
            assert!(!displayed.contains('\u{2014}'), "{displayed}");
        }
        assert!(window_title_matches(&window_title, Some(&track)));

        track.title.push_str(" — Live");
        let window_title = format_window_title(Some(&track));
        assert_eq!(window_title, "Midnight City — Live · M83");
        assert!(window_title_matches(&window_title, Some(&track)));
        assert_eq!(notice_for(&track).title, "Midnight City — Live");
    }

    #[test]
    fn window_title_formats_song_and_artist() {
        assert_eq!(format_window_title(None), "Lirel");
        let mut tr = sample_track();
        assert_eq!(format_window_title(Some(&tr)), "Midnight City · M83");
        tr.artist.clear();
        assert_eq!(format_window_title(Some(&tr)), "Midnight City");
        tr.title.clear();
        assert_eq!(format_window_title(Some(&tr)), "Lirel");
    }

    #[test]
    fn notice_formats_body_and_artwork_url() {
        let mut tr = sample_track();
        let n = notice_for(&tr);
        assert_eq!(n.title, "Midnight City");
        assert_eq!(n.body, "M83 · Hurry Up, We're Dreaming");
        assert_eq!(
            n.art_url.as_deref(),
            Some("https://example.test/360x360.jpg")
        );

        tr.album.clear();
        let n2 = notice_for(&tr);
        assert_eq!(n2.body, "M83");
    }

    #[test]
    fn notification_gate_respects_toggle_focus_sync_and_dedup() {
        let tr = sample_track();
        assert!(!should_notify(false, false, false, None, &tr));
        assert!(!should_notify(true, true, false, None, &tr));
        assert!(!should_notify(true, false, true, None, &tr));
        assert!(!should_notify(true, false, false, Some("track-42"), &tr));
        assert!(should_notify(true, false, false, Some("track-41"), &tr));
        assert!(should_notify(true, false, false, None, &tr));
    }
}
