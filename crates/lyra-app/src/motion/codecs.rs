use std::ffi::{OsString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::{env, fs, ptr};

use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};

use crate::{app::Lyra, update};

const REVISION: &str = match option_env!("LYRA_COVER_CODEC_REVISION") {
    Some(revision) => revision,
    None => "dev",
};
const SYSTEM_ONLY: &str = "use-system-decoder";
const PLUGIN_ENV: [&str; 4] = [
    "GST_PLUGIN_SYSTEM_PATH_1_0",
    "GST_PLUGIN_PATH_1_0",
    "GST_PLUGIN_SCANNER_1_0",
    "GST_REGISTRY_1_0",
];
// Keep the shared objects loaded once GStreamer has initialized its global registry.
static PRIVATE_RUNTIME: OnceLock<[Library; 4]> = OnceLock::new();
static HOST_SUPPORT: OnceLock<Vec<Library>> = OnceLock::new();
static BUNDLE_FAILED: OnceLock<()> = OnceLock::new();

#[derive(Default)]
pub enum CodecSetup {
    #[default]
    Idle,
    Preparing,
    Restart,
    UseSystem,
    Failed(String),
}

fn revision_dir() -> Option<PathBuf> {
    Some(
        dirs::data_local_dir()?
            .join("lyra/cover-codecs")
            .join(REVISION),
    )
}

fn is_bundle(dir: &Path) -> bool {
    dir.join("gst-plugin-scanner").is_file()
        && dir.join("libgstreamer-1.0.so.0").is_file()
        && dir.join("plugins/libgstopenh264.so").is_file()
}

/// Prime the private GStreamer registry before Rune starts threads. Rune's
/// subsequent dlopen calls find the same libraries by their SONAMEs.
pub fn init_linux_video() {
    let Some(revision) = revision_dir() else {
        return;
    };
    let dir = revision.join("cover-codecs");
    if revision.join(SYSTEM_ONLY).is_file() || !is_bundle(&dir) {
        return;
    }
    if let Err(error) = load_bundle(&dir) {
        let _ = BUNDLE_FAILED.set(());
        log::warn!("animated-cover runtime: {error}");
    }
}

pub(crate) fn check_linux_video() -> bool {
    let before = PLUGIN_ENV.map(env::var_os);
    let linker_path = env::var_os("LD_LIBRARY_PATH");
    init_linux_video();
    // Normally Rune enables native media when the window event loop starts.
    rune::media::video::enable_playback();
    super::decoder_available() == Some(true)
        && before == PLUGIN_ENV.map(env::var_os)
        && linker_path == env::var_os("LD_LIBRARY_PATH")
}

fn load_bundle(dir: &Path) -> Result<(), String> {
    HOST_SUPPORT.get_or_init(|| {
        // The graphics driver may need newer versions than the codec pack.
        // Prefer its host libraries when a codec dependency shares a SONAME.
        ["libelf.so.1", "libzstd.so.1"]
            .into_iter()
            .filter(|name| dir.join(name).is_file())
            .filter_map(|name| {
                // SAFETY: use the host dynamic linker's normal library search.
                unsafe { Library::open(Some(name), RTLD_NOW | RTLD_LOCAL) }.ok()
            })
            .collect()
    });
    let open = |name| {
        // SAFETY: the release archive was verified before installing these libraries.
        unsafe { Library::open(Some(dir.join(name)), RTLD_NOW | RTLD_LOCAL) }
            .map_err(|error| error.to_string())
    };
    let libraries = [
        open("libgstreamer-1.0.so.0")?,
        open("libgstapp-1.0.so.0")?,
        open("libgstvideo-1.0.so.0")?,
        open("libgstallocators-1.0.so.0")?,
    ];
    type GstInit =
        unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char, *mut *mut c_void) -> c_int;
    // SAFETY: gst_init_check has this C ABI in GStreamer 1.0.
    let init = unsafe { libraries[0].get::<GstInit>(b"gst_init_check\0") }
        .map_err(|error| error.to_string())?;
    let values = [
        dir.join("plugins").into_os_string(),
        OsString::new(),
        dir.join("gst-plugin-scanner").into_os_string(),
        dir.with_extension("registry.bin").into_os_string(),
    ];
    let previous = PLUGIN_ENV.map(env::var_os);
    // SAFETY: this runs in main before the window, app workers or media pipelines.
    // GStreamer initializes its registry synchronously, using a separate process
    // to scan plugins. No application threads can read the temporary environment.
    let initialized = unsafe {
        for (key, value) in PLUGIN_ENV.into_iter().zip(values) {
            env::set_var(key, value);
        }
        let ok = init(ptr::null_mut(), ptr::null_mut(), ptr::null_mut()) != 0;
        for (key, value) in PLUGIN_ENV.into_iter().zip(previous) {
            if let Some(value) = value {
                env::set_var(key, value);
            } else {
                env::remove_var(key);
            }
        }
        ok
    };
    let _ = PRIVATE_RUNTIME.set(libraries);
    initialized
        .then_some(())
        .ok_or_else(|| "GStreamer initialization failed".to_string())
}

/// Install in a staging directory so a partial download never becomes a runtime.
fn install() -> Result<(), String> {
    let failed = || tr!("settings.covers_install_failed").to_string();
    let dest = revision_dir().ok_or_else(failed)?;
    if is_bundle(&dest.join("cover-codecs")) {
        return Ok(());
    }
    let root = dest.parent().ok_or_else(failed)?;
    fs::create_dir_all(root).map_err(|_| failed())?;
    let work = tempfile::tempdir_in(root).map_err(|_| failed())?;
    let unpack = work.path().join("unpack");
    fs::create_dir(&unpack).map_err(|_| failed())?;
    update::fetch_cover_codecs(work.path(), &unpack)?;
    if !is_bundle(&unpack.join("cover-codecs")) {
        return Err(failed());
    }
    match fs::rename(unpack, &dest) {
        Ok(()) => Ok(()),
        Err(_) if is_bundle(&dest.join("cover-codecs")) => Ok(()),
        Err(e) => {
            log::warn!("cover codecs: could not install: {e}");
            Err(failed())
        }
    }
}

fn prepare(
    decoder_available: bool,
    tried_bundle: bool,
    system_only: bool,
    install: impl FnOnce() -> Result<(), String>,
) -> Result<CodecSetup, String> {
    if decoder_available || system_only {
        Ok(CodecSetup::Idle)
    } else if tried_bundle {
        Ok(CodecSetup::UseSystem)
    } else {
        install().map(|()| CodecSetup::Restart)
    }
}

impl Lyra {
    pub fn ensure_cover_codecs(&mut self) {
        if option_env!("LYRA_COVER_CODEC_DOWNLOAD") != Some("1")
            || !rune::media::video::playback_enabled()
            || self.handle.is_none()
            || self.be.mock
            || self.offline_mode
            || self.animated_artwork_px == 0
            || matches!(
                self.cover_codec_setup,
                CodecSetup::Preparing | CodecSetup::Restart
            )
            || super::decoder_is_available()
        {
            return;
        }

        self.cover_codec_setup = CodecSetup::Preparing;
        self.spawn(
            "animated-cover support",
            |_| {
                let Some(available) = super::decoder_available() else {
                    return Ok(CodecSetup::Idle);
                };
                prepare(
                    available,
                    PRIVATE_RUNTIME.get().is_some() || BUNDLE_FAILED.get().is_some(),
                    revision_dir().is_some_and(|dir| dir.join(SYSTEM_ONLY).is_file()),
                    install,
                )
            },
            |s, result| {
                s.cover_codec_setup = result.unwrap_or_else(CodecSetup::Failed);
                if s.animated_artwork_px != 0 && matches!(s.cover_codec_setup, CodecSetup::Restart)
                {
                    s.show_info_toast(tr!("settings.covers_restart_note"));
                }
                true
            },
        );
    }

    pub fn restart_for_cover_codecs(&mut self, tx: &mut rune::Tx) {
        if matches!(self.cover_codec_setup, CodecSetup::UseSystem)
            && revision_dir().is_none_or(|dir| fs::File::create(dir.join(SYSTEM_ONLY)).is_err())
        {
            self.show_error_toast(tr!("settings.covers_install_failed"));
            return;
        }
        self.flush_prefs();
        match update::restart_current() {
            Ok(()) => tx.quit(),
            Err(msg) => self.show_error_toast(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_working_decoder_and_system_only_mode_skip_the_download() {
        assert!(matches!(
            prepare(true, false, false, || panic!("system decoder is available")),
            Ok(CodecSetup::Idle)
        ));
        assert!(matches!(
            prepare(false, false, true, || panic!(
                "user chose the system decoder"
            )),
            Ok(CodecSetup::Idle)
        ));
    }

    #[test]
    fn installs_once_and_offers_a_fallback_if_the_bundle_cannot_decode() {
        assert!(matches!(
            prepare(false, false, false, || Ok(())),
            Ok(CodecSetup::Restart)
        ));
        assert!(matches!(
            prepare(false, true, false, || panic!(
                "the bundle is already installed"
            )),
            Ok(CodecSetup::UseSystem)
        ));
        assert!(matches!(
            prepare(false, false, false, || Err("download failed".into())),
            Err(error) if error == "download failed"
        ));
    }
}
