# Changelog

All notable changes to Lirel are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.8.2] - 2027-01-02

### Added
- Playlist and song pins now sync with your Apple Music account, separate from offline downloads and local playlist order. Use Pin Song in a song menu, and drag pinned playlists to reorder them.
- Editable playlists can be reordered and have individual songs removed, including one copy of a repeated song. Deleting an owned playlist asks for confirmation, while read-only playlists and Favorite Songs stay protected.
- Song menus can remove a song from Favourites or choose Suggest Less. Artist pages, including artists from your library, can favourite or unfavourite the artist from their menu.
- Apple Music playlist folders now appear in the sidebar and on the Playlists page, including nested folders. Expand and collapse them to browse their playlists; pinned playlists stay in Pins and the flat list remains if folders can't load.
- Settings → Apple Music account shows your profile photo, display name and handle when Apple provides them, along with subscription status and storefront. Profile details and the avatar stay tied to the signed-in account and clear on sign-out.
- Animated artist portraits and editorial playlist covers now play on their pages when Apple provides a loop.
- On Linux, animated covers now decode with a built-in H.264 decoder. Enabling them needs no codec download, system codec package or restart, and the animated-cover setup prompts in Settings are gone. Linux releases no longer include a separate cover-codecs archive.
- Settings → Audio quality has an opt-in Apple binaural spatial mix. On two-channel outputs with Headphone Spatial Audio, eligible songs play Apple's pre-rendered binaural AAC mix instead of local rendering, falling back to Dolby Atmos or Dolby Audio when unavailable. Bit-perfect audio bypasses it.
- Parametric EQ carries over your 10-band curve and lets you add, remove or bypass up to 24 filters. Drag points on the response graph to adjust frequency and gain, or scroll over a point to change Q. Automatic preamp follows the output sample rate.
- Save named EQ presets, import Equalizer APO, AutoEQ, Squiglink or Peace profiles, and export filters and preamp in Equalizer APO format.
- Apple Music links open in Lirel, whether Lirel starts from the link or is already running. Album, song, artist and playlist links open the matching page, and song links reveal the song in its album. Lirel registers `music`, `musics`, `itms` and `itmss` on Linux and Windows without claiming ordinary web links.
- Long song titles in the player bar, full-screen Now Playing and both MiniPlayer layouts scroll when they don't fit while music plays. Paused, unfocused, hidden or reduced-motion windows keep them still.
- Settings → Appearance has interface zoom from 80% to 200%, also available with Ctrl/⌘ with `+`, `−` or `0`. Lirel remembers the zoom and keeps window controls reachable in compact windows and smaller displays.
- Search reads Apple's current music video results and shows music videos as separate cards with a Watch on Apple Music action that opens the video in your browser. Videos stay out of songs and don't offer song actions.
- Lirel keeps a small, private, rotating crash log with panic time, version, OS, architecture and source location only. Panic messages, thread names, environment paths, account details and listening data never go in it.

### Changed
- Home builds cards near the visible part of each shelf as you scroll. See All still opens the full grid.
- Sung words in lyrics rise and stay raised until the line ends, and long held words glow softly letter by letter, as in the Apple Music app.
- Search matching, lyric highlighting, crossfades and AutoMix blends do less work. Long song lists in Search only draw the rows on screen.
- Animated covers pause when off screen or the window is not focused, stay playing while still visible during navigation, and stop when replaced.
- Crossfade and AutoMix now blend songs with different sample rates on shared output by converting the incoming song to the active output rate for the overlap and remainder, so the output stays on one rate. Exclusive output still only blends matching rates, and Bit-perfect audio bypasses mixing.
- AutoMix trusts beats and phrases more carefully, including half- and double-time matches, avoids stacking vocals during a blend, and falls back to a smooth crossfade or leaves the song's ending intact when analysis or audio isn't usable. Same-album songs stay gapless.
- Artist and album credits in the MiniPlayer now open their pages, like the credits in the player bar and full-screen Now Playing.
- Dragging a song in a long playlist scrolls at the top and bottom edges and saves the move once when you let go; dragging pinned playlists previews the new order and saves it once on release. Escape or a cancelled touch drag leaves the order unchanged.
- When the window is hidden, minimized or fully covered, Lirel pauses visual work such as lyrics preparation, transitions, toasts, setup progress and animated-cover decoding. Playback, AutoPlay retries, listening history, downloads, updates and DRM restore keep going.
- Linux releases now publish only `Lirel` packages. The installer selects the `Lirel` tarball from `SHA256SUMS` and still installs older releases named `Lyra`.
- The Arch and CachyOS package in this repository is now `lirel-bin` and conflicts with the unrelated AUR package named `lyra-bin`. The packaging guide explains how to switch.
- With Sound Check off, Lirel can reduce volume jumps on repeat plays of Dolby Atmos songs. It applies a fixed adjustment once it has measured the same song in full, both in stereo and in Atmos on your current output layout. Loud peaks can limit the boost.
- Lirel measures Dolby Atmos separately for stereo, binaural, 5.1 and 7.1. It discards older Atmos measurements that lack an output layout and keeps other saved levels. Sound Check metadata follows the correct recording through quality changes and repeats.

### Fixed
- Fixed an intermittent startup crash on X11 by updating the window toolkit.
- Artists with only a square photo have it across the full header, and going back from their page fades cleanly.
- Both Play buttons on an artist page follow the accent colour you picked.
- Artist pages show Top Songs and the latest release as soon as they arrive. The rest of the page and the albums follow without moving the songs already on screen.
- If the rest of an artist page fails to load, a Try Again button reloads it without hiding the songs.
- Search results no longer wait for slow suggestions from earlier in your typing. Picking a suggestion lets a search that has not shown results yet finish. A new set of song results for the same query replaces the old rows.
- Lirel checks the playlist order and signed-in account before saving a reorder or removal. Avoid simultaneous edits on other devices because Apple Music offers no documented way to make the check and save atomic.
- Large playlist additions are sent in batches of up to 100 songs. Lirel checks which songs arrived before adding the rest and refreshes the library after a lost or timed-out create response.
- Opening Library Artists no longer requests favorite status for every artist. Lirel checks the selected artist when you open their page.
- Rapid EQ edits keep the last setting. Strong boosts retain their preamp attenuation when you turn off Auto or import an exported preset.
- Song and artist favourites stay tied to the signed-in account and clear on sign-out. A failed or incomplete lookup no longer shows a song as not favourite, and a delayed answer can't overwrite a newer change.
- Sound Check measures Apple's binaural mix separately from stereo and locally rendered Atmos, and a quality upgrade keeps an active binaural mix playing.
- Lirel redraws less of the screen when you open or close Now Playing and as synced lyrics move.
- In Immersive, the artwork fades softly just before the lyrics and keeps its framing.
- Song thumbnails keep their size when the playing track changes.

## [0.8.1] - 2026-12-31

### Added
- Swipe sideways with two fingers on a trackpad to go back or forward on a page, or to change songs over the player.
- The Apple-style playback bar shows Hi-Res Lossless when a lossless song plays above 48 kHz.

### Changed
- Artwork and controls now move into place as you switch views. The Apple-style playback bar keeps the song and playback controls visible as the window narrows.
- Full-screen Now Playing has a sharper cover in large windows and opens the lyrics at the current line. In Immersive, the cover and controls glide into place when you open or close the lyrics or the queue. Classic has a larger cover and controls, and its lyrics grow with the window.
- Artist pages open with a large photo that runs the full width of the page, or the artist's portrait if there is no wide photo. As you scroll, the photo fades, and the name and Play move to the top bar.
- The window title, notifications, tray and terminal player now separate names with a middle dot, as in "Song · Artist". Messages use ordinary punctuation instead of long dashes.

### Fixed
- On Windows, Lirel now reserves the resources it needs for Apple Music sign-in at startup, before graphics drivers can claim them.
- On Windows 10 versions 1809 to 1909, Lirel can detect a refused connection without waiting for the polling timeout.
- Dragging a song in a playlist that changes before you let go no longer moves a different song.
- Holding down F or L switches full screen or the lyrics once.

## [0.8.0] - 2026-12-29

Lyra is now called Lirel. Your account, settings and downloads stay where they are. Update as you always do: in Settings on Linux, or with the new installer on Windows.

### Added
- On Linux, `lirel` opens the terminal player and `lirel-desktop` opens the window. `lyra`, `lyra-cli` and `lyra-desktop` still work.
- On Windows, the output list in the player bar has a switch for Bit-perfect audio.
- Settings has a card to support Lirel with a donation, through Buy Me a Coffee or, in India, any UPI app. It also asks after an update, at most once a month, with a letter that comes out of an envelope, with a soft sound of paper. The sound follows the volume, and there is none over music or with Bit-perfect audio on.

### Changed
- While Bit-perfect audio is on, the controls it leaves out are dimmed: Lirel's volume, playback transitions, Sound Check, Sing-Along, the equalizer and Dolby Atmos.
- The equalizer has an automatic preamp, on by default, in place of the peak limiter. It turns the music down just enough for the boosts of a preset or your own curve, so loud songs keep their full dynamics. Presets with boosts are quieter than before. To set the level yourself, move the Pre slider or turn off Automatic preamp. A preamp you had already set stays as it is.

### Fixed
- In full-screen Now Playing, clicking the selected Playing Next button closes the list, like the Lyrics button does.
- After a device refuses a song in bit-perfect mode, choosing another output waits for you to press Play.
- Switching Bit-perfect audio, playing, pausing and seeking in quick succession always ends with what you did last. An earlier step could finish late and start the music again, at full volume.
- On Windows, Bit-perfect audio asks each device which formats and buffer sizes it takes, so it works with more of them.
- Bit-perfect audio stays lossless on a slow connection. It could change to AAC in the middle of a song.
- On Windows, the background of Settings and Home no longer turns black while you scroll after changing from a dark theme to a light one.
- On Windows, the window gets its earlier size and position back after it was maximized, and when you leave the MiniPlayer.
- Double-clicking the MiniPlayer no longer maximizes it.
- On Windows, the window buttons stay visible over the artwork in full-screen Now Playing.
- On Windows, animated covers no longer stay off until you restart when the first check for video support is slow.
- Settings changed just before you quit are no longer lost.
- The equalizer no longer takes about 1 dB off loud songs on top of what your curve needs.
- Album cards show the explicit mark, also in Other Versions, Latest Release and search results. The clean and explicit versions of an album used to look the same there. (#125)

## [0.7.6] - 2026-12-28

### Added
- On Windows, Settings → Playback has Bit-perfect audio. It sends lossless stereo music to your device in exclusive mode, at the song's own sample rate and with its full bit depth, but without Lyra's volume or effects. Set the volume on your device. It is off by default.

### Changed
- On Linux release builds, turning on animated covers downloads MP4 and H.264 support if the system needs it.
- Lyra keeps the screen on while fullscreen lyrics are visible.

### Fixed
- Press Escape or click the selected Lyrics button to close the lyrics in full-screen Now Playing. In a narrow window, the cover then grows.
- On COSMIC, the minimize, maximize, and close buttons appear in Lyra's top bar by default.
- When the next song fails just as it starts, the error and Play are about that song. They could be about the one before.

## [0.7.4] - 2026-12-28

### Added
- Lyra is available in Simplified Chinese. It follows the system's language, and Settings → Appearance has a choice of language. Titles from Apple Music are not affected. No native speaker has checked the text yet, so corrections are welcome in #79.
- Settings → Appearance lets you choose Immersive or Classic for full-screen Now Playing. Classic brings back the separate square album cover, controls below it, and the original lyrics layout, while keeping the latest lyrics timing and playback improvements.
- Songs that Apple Music has in Dolby Audio play in it when Dolby Atmos is on in Settings, for example on Outkast's *Stankonia*. They have a 5.1 mix without Atmos, and only their stereo version used to play. Their badge says Dolby Audio. It used to say Dolby Atmos. (#120)

### Fixed
- Turning off listening history also deletes the recovery copy of the plays waiting for Apple Music. Disconnecting Last.fm does the same for its queue.
- When you stop refreshing a downloaded playlist, the songs it has already downloaded stay and play offline.
- A playlist that is still being saved when you sign out or switch accounts can't add songs to the next account.
- Lyra recognizes Apple's Favorite Songs playlist by the mark Apple gives it, whatever the language of its title. Lyra mostly relied on the English title. In other languages, songs you had marked as favorites elsewhere could lack their star and be missing from Favorite Songs (Smart), and the playlist could keep an order of Lyra's own. (#113)
- The AppImage starts the terminal player with options such as `--help`, `--version` and `--mock search`. They used to open the window.

## [0.7.3] - 2026-12-28

### Added
- Optional animated album covers in Now Playing and on album pages, adapted from AP12314’s work in #90. Enable them in Appearance. They share the media cache and respect Reduce motion.
- On Linux, Settings → Appearance can limit animations to 60 fps when you leave Lyra alone. This can save power on high-refresh displays. The limit is off by default and takes effect after you restart Lyra.
- Lyrics in another script show how they are pronounced, with the original under each line, for songs where Apple Music has this. A switch in the lyrics options turns it off. Another one shows Apple's translation.
- Three dots count down a long intro, as in Apple Music. They used to appear only between two lines.
- When only part of a long playlist reaches Apple Music, "Add the Rest" adds the songs that aren't in it. The button is in the message and in the playlist's "…" menu until you close Lyra. It can take half a minute, because Apple Music shows new songs with a delay and Lyra checks what arrived first.
- Covers of albums, playlists, songs and artists have a menu with Play Next, Add to Playlist, Download and more. Right-click the cover, or use its "…" button.
- Albums with several discs show where each disc begins.
- Press Ctrl+R to load the open page, Home and your library again, for example after adding a song on your phone.
- Stop a running download with the Stop button on the Downloaded page or from the menu of what you are downloading. The songs it has finished stay.

### Changed
- In a wide window, the cover fills the left half of full-screen Now Playing and fades into the light behind the lyrics or the queue. The song and its controls are on a glass card on the cover. (Design by AP12314, #90)
- The lyrics in full screen grow with the window. Lines that need several rows break into rows of about the same length, in the side panel too.
- With the lyrics and the queue closed, the cover in full screen grows with the window.
- The MiniPlayer always shows the song and its controls, now with shuffle, repeat, Favourite and the player menu. The cover fades out behind them. Lyrics and the queue fill the window over the cover's colours. (Design by AP12314, #90)
- Backing vocals are on a smaller line of their own and light up while the lead goes on.
- Plays wait for Last.fm for two weeks, which is how long Last.fm accepts them, however many there are.
- The crossfade setting says that songs with different sample rates follow each other without a blend.

### Fixed
- A line stays lit until it is sung, also when the next singer has already begun. Before, the end of many lines went dark too early.
- Lyrics no longer run up to 0.7 seconds ahead of or behind the song. The clock they follow used to ignore a difference that small.
- Lyrics and the time shown wait for Bluetooth headphones, which play everything a moment later.
- Lyrics fit the Dolby Atmos version of songs whose Atmos mix starts later than the stereo one, by up to several seconds.
- The word being sung no longer has a glow around it, which looked like a box on Hindi lyrics.
- When lyrics can't be loaded, Lyra says so and lets you try again. It used to say that the song has none.
- Lyrics scroll back to the top when you go back to before the first line.
- When you go on after a pause, the lyrics and the time no longer jump ahead for a moment.
- Lyra says so when a song, album or playlist can't be added to your library. Before, the mark disappeared again without a word.
- Lyra no longer drops the listening history waiting for Apple Music when it can't read its file.
- Signing out of Last.fm and turning off listening history delete the waiting plays even if Lyra couldn't read their file. If Last.fm plays can't be deleted, Lyra says so.
- Lyra says so when it can't save which duplicates you hid.
- Lyra no longer closes when a sheet for a new playlist goes away while you type in it, for example because the MiniPlayer opens from the tray.
- Lyra no longer closes on a malformed date in a song that a smart playlist sorts or filters by date. Thanks to [Antonio Pavón](https://github.com/AP12314) for both playlist fixes (#101).
- Artists from your library open their Apple Music page from search, and Play starts their station. Artists that are only in your uploads open in your library.
- When you switch quickly between audio outputs, the last one you choose is used. A slow one that failed could stop the music.
- Searching your library finds titles made of symbols, like "÷".
- Song info for your uploads opens without asking Apple for a song it doesn't have.
- Pin Playlist is in the menu of playlists you haven't opened yet.
- The queue shows 50 songs and says how many more there are.
- Pages that can't load show the real reason. "Check your connection" is only there when the connection is the problem.
- Shuffle and repeat are off while a station plays, because they do nothing there.
- With the Apple Music playbar style, the "…" menu is there when nothing plays.
- Turning shuffle off while a Play Next song plays goes on with the album. The rest of it used to be gone. Waiting Play Next songs also stay next when you turn shuffle on or off.
- In the terminal player, picking a song in the queue plays the song you see and keeps the rest of the window's queue. It used to cut the queue to about 50 songs.
- The terminal player goes on with the next song when Apple refuses one, and shows why. It used to stop there, or try the same song again.
- The terminal player no longer stops responding when a newly chosen album or playlist can't start.
- Without the window, the terminal player follows your sound settings: output device, equalizer, Sound Check, transitions and Sing-Along.
- Searching in the terminal player finds artists, and R in an open album or playlist loads that one again.
- Chinese, Japanese and Korean titles no longer break the lines of the terminal player, and song lengths fit in narrow terminals.
- On Windows, `lyra-cli` uses your sign-in from the window, and `lyra-cli play` plays instead of ending with an error.
- The AppImage starts the terminal player with commands such as `tui` or `search`.
- Play and Shuffle on a playlist follow the sorting and filter you see.
- When an album or playlist can't be loaded, its Play button says why. It used to do nothing.
- Clicking a music video opens it in your browser and leaves your music playing. It used to stop the music with "This song is unavailable". Music videos in a playlist are skipped.
- A station asks Apple again when its next songs couldn't be loaded. It used to stop for good after a short connection problem.
- Ctrl+L scrolls to the playing song in sorted and filtered lists, and works from the MiniPlayer.
- Ctrl+F, Ctrl+L, Ctrl+N and Ctrl+Alt+M no longer open something behind a dialog or the first setup.
- With AutoPlay, the music goes on when Apple first has no songs to suggest at the end of the queue. It used to stop for good.
- A song you removed from your favorites on another device loses its star when you refresh.
- After starting in Offline Mode, Lyra checks for updates again once you go online.
- A sound quality you choose while a song is paused applies when you press Play.
- You stay signed in when the web token that Lyra gets from Apple runs out, which happens every 70 days. Lyra gets the next one by itself. It used to end your library session and stop Apple Music songs until you signed in again.
- When Apple does end your library session, Lyra always says so, and Apple Music songs keep playing.
- Signing in again always renews the library session too. It used to keep the old one, also for another Apple Account.
- Your library stays on screen while Lyra loads it again after you add something. It used to go empty, which took long in a large library. A new album's artist appears in Artists right away.
- Songs you play in Offline Mode reach your Apple Music history when you go online. Turning Offline Mode on used to delete the plays that were still waiting.
- Home shows Recently Played once when Lyra isn't in English.
- After you change the quality, Dolby Atmos or Spatial Audio while paused, the next song follows without a gap again, and crossfade and AutoMix work.
- Sound Check no longer plays the stereo version of a song at the level it measured for the Dolby Atmos version, or the other way round. Lyra measures your songs again as you play them.
- Turning Sound Check on or off or changing its target just before a song ends reaches the next song too. It used to jump to the old level and stay there until it ended.
- Sound Check follows when a song changes between Dolby Atmos and stereo with your connection. The stereo version used to keep the level meant for the Dolby Atmos one until the song ended.
- Sound Check also learns the level of a song whose quality changed with your connection while it played.
- Your uploaded AAC songs follow each other without a gap when they belong together. Lyra used to play the short silence that AAC files have at their start and end.
- Clicking anywhere in a search or filter field lets you type. The space around the text, and the gap before the clear button, used to do nothing.
- Search marks artists that are in your library.
- Media controls on Linux can show and set shuffle and repeat, bring a covered window to the front, and go back on the first song. They also follow a volume set with `lyra vol`.
- Notifications on Linux show names with "&" or "<" in full, and always the newest song when you skip quickly.
- When Last.fm refuses your API key, Settings says so. Scrobbling used to stop without a word.
- A mistake in a theme file is shown when you reload themes, and the theme in use stays. Lyra used to switch back to the standard look.
- Uninstalling lists the folders with downloads and cached music that stay.
- With AutoMix, a song plays to its end when the next one can't be loaded. Its last seconds used to be cut off.
- After one of your uploaded songs, the Apple Music songs that follow change quality with your connection again.
- Turning Offline Mode off while Lyra is still starting works. Apple Music songs used to fail until you turned it on and off again.
- Turning Offline Mode on stops a running download. It used to go on using the network.
- A playlist download goes on when one song can't be downloaded, and the Downloaded page names the songs that are missing. Before, it stopped at that song every time.
- Downloading an album, playlist or song again after choosing another quality replaces the files. "Download again" is in the "…" menu, and it also gets songs that were added to a playlist since.
- Downloads marked "Available offline" also play when the connection is gone and Offline Mode is off.
- Seeking in a song works after its download was removed.
- If the key of a download no longer works in Offline Mode, Lyra says how to refresh it instead of showing a general error.
- Trying an interrupted playlist download again no longer downloads finished songs a second time after the playlist was changed.
- Messages about playback and downloads no longer begin with "engine:".
- Searching Your Library says when a part of it couldn't be loaded, with a button to try again. It used to say there were no matches.
- Space presses the focused button in a dialog. It used to pause the music behind it.
- Uninstalling on Linux leaves programs alone that only share Lyra's command names, and installing no longer replaces them.
- A song goes on when the network is away for a while, as long as enough of it has arrived. Before, a few seconds without a network could stop it a minute later.
- Lyra can change the quality again after a long pause, when the address of the song has expired.
- If the Apple Music session can't start, for example because another Lyra is using it, Lyra tries again when you play a song and tells you the reason. Before, it asked you to sign in until you restarted it.
- When a song can't be played, Lyra says why and goes on with the next one. Without a connection it stays where it is.
- A song whose download is damaged is streamed when you are online.
- Songs play on networks that only have IPv6.
- On Windows, a song goes on after the PC was asleep instead of failing with "no progress".

## [0.7.2] - 2026-12-27

### Changed
- Opening Lyra while it is already running goes back to the open window. On some Wayland desktops the window is only highlighted if another one covers it. A second copy used to start, and the two overwrote each other's settings.

### Fixed
- Songs keep playing when a key from Apple expires during a long session. Lyra gets a new one and continues. Before, every song could fail until you restarted Lyra. Thanks to @wangjirong670 (#82).
- An update that fails partway, for example on a full disk, leaves the installed version working.
- Lyra says so when songs can't be added to a playlist or a playlist can't be created. Before, the songs disappeared from the list again without a word.
- When only part of a long playlist can be saved to Apple Music, Lyra says how many songs Apple Music confirmed. It used to say that the playlist couldn't be created, and trying again made a second one.
- Lyra no longer replaces your play counts, listening history, smart playlists, hidden duplicates or waiting Last.fm plays with empty ones when it can't read their file.
- Up to 5,000 plays wait for Last.fm while you are offline, up from 500.

Apart from #82, everything in this release comes from a code review by [Antonio Pavón](https://github.com/AP12314). Thank you.

## [0.7.1] - 2026-12-26

### Changed
- The volume changes while you drag the slider, not only when you let go (#64).

### Fixed
- When Lyra finds that your Apple session is gone, it says so and Settings asks you to sign in again. Until then, songs that need a key from Apple are refused with that message instead of stopping after 15 to 30 seconds (#65).
- High-resolution mouse wheels, such as Logitech MX, scroll smoothly on Linux. The page used to jump on each small step of the wheel (#69).
- With your system set to Chinese, Lyra shows song, artist and album names in Chinese wherever Apple Music has them, also with an account from another country. Before, an account from the US, for example, got them in English. Thanks to @wangjirong670 (#78).

## [0.7.0] - 2026-12-26

### Added
- Lyra now runs on Windows 10 (version 1809 or later) and Windows 11 on x64 PCs. The installer adds Lyra to the Start menu for your account.

### Fixed
- Lyra verifies Apple Music server certificates during sign-in and playback. Thanks to [Antonio Pavón](https://github.com/AP12314) for the report.
- When the sign-in request cannot reach Apple, Lyra says so instead of "Apple rejected the sign-in" or "That code didn't work".
- Songs downloaded right after you first sign in on a computer play in Offline Mode. Apple has to allow each computer to play offline first, and on a new one Lyra asked too early and not again. The songs had no key for it until you restarted Lyra and played them once.
- Downloads without a key get one when you open Lyra with a connection. You no longer have to play each of them once.

## [0.6.6] - 2026-12-25

### Added
- Click the volume icon or press `M` to mute, and again to go back to the same volume.
- Settings can keep Dolby Atmos for outputs that make it spatial. With "Only with surround or Spatial Audio" on, Atmos plays on 5.1 and 7.1 outputs and on headphones with Headphone Spatial Audio. Stereo outputs get the quality you chose.

### Changed
- All 8 lyrics fonts now come with Lyra, so they look the same on every computer. The default is Inter's display cut in bold, the closest open font to the SF Pro that Apple Music uses. If you have SF Pro installed, Lyra uses that.
- The interface and lyrics fonts are picked from a menu that shows each font, in Settings and over the lyrics.
- The moving cover behind full-screen Now Playing and lyrics looks as it did before 0.6.3 again. It needs more graphics work.

### Fixed
- The Bold lyrics weight works in every built-in font. It did nothing in the default one and in fonts installed with a single weight.
- One lyrics size gives letters of about the same height in every built-in font.
- Album and playlist covers no longer flicker or go blank for a moment when you scroll, stop scrolling or come back to the window.
- Songs that Apple does not offer as a stream now play, in AAC at 256 kbps. Apple only has them as a file, which Lyra can now open. You can also download them (#54, #47).
- Downloaded Apple Music songs play in Offline Mode after you restart Lyra, in every quality. Lyra lost their keys when it closed and asked you to connect again. Songs you downloaded before this update need one more connection.
- A late answer from Apple about the account you just left no longer signs you out of the new one.
- Settings no longer says that Last.fm API keys are free. Last.fm now only lets Pro subscribers create new ones, but keys that already exist keep working (#48).

## [0.6.5] - 2026-12-24

### Fixed
- Lyra no longer crashes on the few songs that Apple does not offer as a stream. It cannot play them, and now says so (#47).
- Lyra no longer crashes with "Illegal instruction" when you sign in, or at start once you are signed in, on processors without AVX2, such as Intel's from before 2013 (#49).

## [0.6.4] - 2026-12-23

### Changed
- The heart no longer offers to undo a favourite, because Apple only lets its own Music apps do that. Lyra tells you when Apple refuses a new favourite.

### Fixed
- Libraries of more than 4,100 songs load completely. Lyra used to leave out the rest without a warning.
- A song whose stream dies continues where it stopped, for example after a very long pause. Play also resumes there instead of starting over.
- Jumping within a song while your internet is down no longer leaves Lyra on Loading for good. After a very long pause, it no longer fails with "not signed in".
- Songs play again as soon as your internet is back after a longer outage or sleep. Apple's copy protection could refuse them for up to 30 seconds.
- Music no longer stops for good when your internet drops at the moment Lyra asks Apple for a song's key.
- The next song plays even if your internet dropped while Lyra was loading its beginning.
- AutoMix no longer cuts off a long, quiet ending.
- Stop also cancels an album, a station or songs requested from a terminal that are still loading.
- After you unplug the audio device you chose, the next song plays on the default device.
- A radio station continues when its next songs arrive after the last one ended.
- Signing out also removes the account's queue, playlists and hidden songs from the window.
- Adding something to your library while Songs is loading no longer leaves Songs loading for good.
- Play Next, Play Last, Add to Playlist and Download work for an album or playlist you have not opened yet.
- A long playlist you start in the terminal player while Lyra is open plays right away. Lyra used to look up every song one by one first.
- Copy Link is no longer offered for playlists and uploads that only your account can open.
- Covers that failed to load come back once your internet does.
- Try Again works for artists in your library, and New, genres and search categories have the button too.

## [0.6.3] - 2026-12-23

### Changed
- Lyra uses much less of the processor and graphics card while music plays. In a test on Intel graphics, Home went from about 120 redraws a second to 4, and full-screen lyrics needed about 40% less graphics work.
- Covers fade from one song to the next, and menus, dialogs, tabs and messages open and close with short animations. With reduced motion on, they switch at once.
- Lyra refreshes the open tab first at startup and builds only the artists you can see, so large libraries open and scroll with less work.
- The terminal player draws only the rows on screen, and only when something changed.

### Fixed
- Songs start quickly after your internet drops for a moment, your Wi-Fi switches networks or your computer sleeps. Lyra used to wait up to 12 seconds on each connection that had died.
- A connection that died no longer counts as a slow network, which made the next songs start in lower quality.

## [0.6.2] - 2026-12-23

### Added
- Search your own library from the Search page, also in Offline Mode. You can filter results by songs, albums, artists, playlists or stations, and catalog results show what you already have in your library.
- The search field completes what you type. Press Tab or the right arrow key to accept.
- Interface font setting: Lyra's bundled Inter, your system font, Rounded, Serif, Mono, or any installed or loaded font.
- Lyrics size and lyrics weight settings.
- While a crossfade or AutoMix (Beta) blends two songs, the next cover moves across the current one in full-screen Now Playing, the playback bar and the MiniPlayer. "Mixing" shows in place of the audio quality while AutoMix blends. With reduced motion on, the covers crossfade instead.

### Changed
- Typing `lyra` in a terminal now opens the terminal player. The new `lyra-desktop` command opens the window. The app menu uses it already, but change your own shortcuts and key bindings that run `lyra`.
- Search results appear on the page as you type, with nothing over them. The suggestions box is off by default, and its entries can be clicked again. Turn it on in Settings under Search.
- Search shows one entry for a song that has several editions, unless you search for an edition by name.
- AutoPlay plays Apple's picks in Apple's order, based on the album or playlist you started from. Lyra no longer reorders them, replaces them after you skip, or fills in from your library and search.
- AutoMix plans each blend from Apple Music's own analysis of both songs. It starts on a phrase, matches tempos up to 16% apart without changing the pitch, swaps the bass on a bar line and avoids two voices at once. Songs that do not match in tempo crossfade or play over the fading ending. Songs Apple marks as unsuitable are left whole.
- Sing-Along keeps more of the band. It finds the singer by frequency and stereo position, so bass, drums and panned instruments stay fuller. If the level was left at 100%, switching it on starts at 15%. Doubled or wide vocals can still be heard.
- Sing-Along and the lyrics font moved into one options button in the lyrics header.
- In full-screen Now Playing, the audio quality sits between the elapsed and remaining time.
- Font settings have their own card in Settings.
- The terminal player shows your first songs as soon as they arrive and adds the rest as they load.

### Fixed
- Search finds up to 25 albums, artists and playlists. Apple had started to leave most of them out of the kind of search Lyra used.
- Lyra plays at the song's own sample rate while another app uses the same output, if your PipeWire settings allow that rate. PipeWire used to keep the other app's rate and resample the music.
- AutoPlay tries again by itself after a network error.
- "No lyrics available" no longer flashes while a new song's lyrics load.
- Libraries with more than 4,000 songs load without repeated pages.
- The terminal player no longer stays blank and ignores keys while your library loads, opens an album or searches.
- A song started in the terminal player while your library loads is followed by all your songs, not only the ones loaded so far.
- Starting Lyra from a terminal no longer prints `__bionic_open_tzdata` or `stopped pagination after 1 pages`. Warnings no longer print over the terminal player. They go to `~/.local/state/lyra/lyra-cli.log`.

## [0.6.1] - 2026-12-22

### Changed
- Lyra's own window frame (Beta) is now off by default on KDE Plasma, because it leaves the window without a shadow and without a resize area outside its edge. You can still turn it on in Settings. Thanks to @dmitthedazed for testing it (#16).

### Fixed
- Song lists in `lyra-cli tui` show each song's length instead of cutting it off.

## [0.6.0] - 2026-12-22

### Added
- True gapless playback, adjustable crossfade, and AutoMix (Beta) beat-aligned transitions between songs.
- Sound Check (EBU R128 loudness normalization) so tracks play at a consistent volume.
- Sing-Along (Beta) real-time vocal reduction right beside synced lyrics in the Lyrics drawer and full-screen Now Playing, with automatic bypass on mono and surround audio.
- Offline Mode (Beta) and offline playback for downloads. Uploaded iCloud Music Library songs, downloaded artwork, and browsing the Downloaded view work with zero internet connection indefinitely, and downloaded Apple Music catalog tracks keep playing offline for about 4 hours while Apple's cached FairPlay key stays valid. See `OFFLINE_PLAYBACK.md`.
- Built-in color themes (Midnight, Nord, Catppuccin Mocha, Catppuccin Latte, Rosé Pine, Gruvbox Dark and Solarized Dark), user JSON theme palettes in `~/.config/lyra/themes/`, and custom `#RRGGBB` accent hex colors with automatic contrast clamping.
- Eight built-in lyrics font presets (Sans, Serif, Poetic, Editorial, Display, Script, Rounded and Mono), plus custom system font selection and local `.ttf`, `.otf` and `.ttc` font loading from `~/.config/lyra/fonts/`.
- Centered floating Apple Music playback bar style modeled on macOS Tahoe Liquid Glass, selectable alongside Lyra's full-width playback bar in Settings under Appearance.
- Rule-based Smart Playlists (Beta) with built-in presets, a rule editor, play-count statistics, and Apple Music export.
- Duplicate Finder (Beta) to spot and clean up repeated songs in playlists and your library.
- Inside-playlist sorting and filtering, plus a Grid and List view toggle on the Playlists page.
- Popular-song star markers on album tracks and unplayed dots on newly added library songs.
- Expandable Top Songs section on artist pages. Thanks to @Riueus (#40).
- Play Next and Play Last actions while a track station is playing. Thanks to @sebacruz1 (#39).
- Last.fm scrobbling (Beta) in Settings with system keyring storage and an offline retry queue.
- `lyra-cli` command-line tool shipped in releases and install scripts, with D-Bus remote control (`org.lyra.Control` and MPRIS2), standalone terminal playback (Beta), and an Interactive TUI (Beta) via `lyra-cli tui`.
- Arch Linux and CachyOS AUR packaging (`lyra-bin` and `lyra-git`) under `packaging/aur/`. Thanks to @Riueus (#38).
- Experimental native Linux ARM64 (`aarch64`) build-from-source support, including AAPCS64 `sret` trampolines and 16 KiB-page `libhybris` support for Apple Silicon Linux. Thanks to @fbocolowski (#33).
- Keyboard shortcuts for full-screen Now Playing (`F`), lyrics toggle (`L`), and reliable `Space` play/pause outside text inputs. Thanks to @fbocolowski (#34).
- Mouse Back and Forward side-button navigation across page history. Thanks to @bambocious (#37).
- Optional Lyra window frame (Beta) that places window buttons inside the top bar on KDE Plasma and other desktops. Thanks to @dmitthedazed (#16).

### Changed
- Improved AutoPlay recommendations with recently played deduplication, artist diversity spacing, skip-triggered re-seeding, and multi-tier fallbacks, plus blended local library and recent suggestions in Search.
- Refined the playback bar, sidebar hierarchy, page heroes, track tables, MiniPlayer strip and square layouts, Equalizer, and Settings cards, and made the ALAC stream quality badge clickable.
- Fixed-palette color themes hide the System, Light and Dark appearance mode toggle in Settings while active so controls match the selected palette.
- Refreshed all documentation screenshots from the live desktop app and rewrote `README.md` for everyday Linux listeners.

### Fixed
- Bounded artwork fetch concurrency with a pooled HTTP client and priority queue to stop startup crashes on large libraries. Thanks to @asamson23 (#31).
- Wired `ALL_PROXY` SOCKS and HTTP proxy environment variables through setup and artwork clients so first-run setup no longer hangs behind a proxy. Thanks to @KoperPlie (#32).
- Kept floating chrome above album artwork transitions when navigating back out of an album view. Thanks to @willco007 (#35).
- Fixed sorting library Songs by Date Added. Thanks to @Kackspn (#36).
- Fixed Lyrics drawer Sing-Along toolbar overlap, Offline Mode error copy, stale FairPlay key eviction when returning online, transition sequence races, radio and duplicate finder edge cases, library audio traits, favorites seeding, MPRIS volume saving, and MiniPlayer strip tiling.
- Fixed distortion with equalizer presets such as Bass Booster, Dance and Electronic. Boosts that would clip are now limited smoothly, and quieter music keeps the full effect. Thanks to @grandsilvergalaxy-hash (#41).
- Switching equalizer presets, moving sliders, or turning the equalizer on or off during playback no longer clicks (#41).

### Security
- Completed a full workspace security audit and hardening pass across all 10 crates, C/assembly FFI shims, and shell scripts (documented in `SECURITY_AUDIT.md`):
  - Replaced the self-updater's external `tar` subprocess with a pure-Rust validated extractor that blocks path traversal, symlinks, special files and decompression bombs, and restricted update downloads to an explicit GitHub HTTPS host allowlist.
  - Hardened Discord IPC socket connections with symlink checks, owner UID validation and `SO_PEERCRED` peer verification. Lyra checks `XDG_RUNTIME_DIR` before `/tmp`.
  - Hardened `install.sh`, `scripts/fetch-fairplay-libs.sh` and `scripts/package-lyra.sh` with strict version and lockfile validation, private `0700` `mktemp` staging directories, exact SHA-256 matching and `--` argument terminators.
  - Hardened fallback DNS lookups with `/dev/urandom` transaction IDs, sender IP/port verification and strict packet bounds checks, plus Bionic FORTIFY `__memchr_chk` bounds checks, C/FFI null guards and password memory zeroing.
  - Enforced `0700` directory and `0600` file permissions across config, credentials, token cache, listening history spool, scrobble queue and FairPlay session storage.
  - Enforced HTTPS-only non-redirecting Last.fm requests, validated external URLs against an HTTPS allowlist, and sanitized terminal control characters in `lyra-cli`.

## [0.5.0] - 2026-12-19

### Added
- Dolby Atmos and 7.1.4 Spatial Audio playback. Turn on **Settings → Playback → Dolby Atmos** and choose **Headphone Spatial Audio** (`Auto`, `On`, or `Off`) for 7.1.4 binaural HRTF on headphones and USB DACs, or discrete 5.1 / 7.1 surround output on multichannel PipeWire sinks.
- Clickable artist and album links in the bottom playbar, Full-Screen Now Playing, track rows, and Track Info sheet, resolving missing catalog IDs on demand.
- Top Picks for You shelf on Home via Apple Music listen-now recommendations.

### Changed
- Faster song startup, seeking, and controls: playback dispatches immediately, audio prefill drops from 125 ms to ~42 ms (two PipeWire quantums), pause/stop/volume/EQ controls wake via PipeWire channels in under 0.05 ms, fallback stream resolution runs in a single pass, and first-packet stream startup is 35% faster with 71% less peak heap.
- Lower CPU, memory, and disk overhead across all crates: 3.87× faster CBCS 1:9 decryption with 9.95× less RAM, 1.63× faster 10-band EQ rendering, 12.5× fewer inactive PipeWire wakeups, zero periodic UI wakeups when paused or idle, virtualized library and tracklist scrolling, streaming Apple Music JSON parsing, debounced settings persistence, and a 48 MiB artwork cache cap.
- Playbar, Full-Screen Now Playing, and MiniPlayer subtitles use a middle dot (`·`) separator instead of an em-dash and keep artist names visible ahead of long album titles.

### Fixed
- Windowed error paths now exit cleanly via `_exit` to avoid native teardown aborts.

## [0.4.4] - 2026-12-18

### Added
- Turn on Discord Rich Presence in Settings → Desktop & MiniPlayer to share the current song, artist, artwork, progress and an Apple Music link. Sharing is off by default and clears when you pause or stop. Uploads without a catalog match stay private.
- Choose Apple Music, Lyra or None under Settings → Appearance → Sidebar logo. None puts Search and the sidebar button on the same row.

### Changed
- The sidebar gives Search more room below the logo and aligns its rounded corners with the panel.

## [0.4.3] - 2026-12-18

### Added
- Choose red, orange, green, blue, purple or pink in Settings → Appearance. Lyra remembers your accent color across restarts and adjusts it for light and dark themes.

### Changed
- The Autoplay infinity button uses your accent color when active and a neutral background when off. Clear Queue sits beside the songs it clears.
- Drag anywhere on an upcoming song to reorder it, just like a playlist in the sidebar. Other songs move aside as you drag. Click to play or use the “…” menu as before.

## [0.4.1] - 2026-12-18

### Added
- Drag a song by its handle to reorder it within Playing Next or AutoPlay without interrupting playback.

## [0.4.0] - 2026-12-18

### Added
- Clear Queue keeps the current song playing and preserves history. It turns off repeat and pauses AutoPlay until you add music. Use the “…” menu to move a song up, down, next or to the end, or remove it from the queue. Station queues stay in order.
- Lyra now reports plays to Apple Music for Recently Played and recommendations. This is on by default. Turn off Use listening history in Settings to stop reporting and clear pending plays.
- Songs uploaded to iCloud Music Library without an Apple Music match now play in AAC, ALAC and MP3 formats.
- Full-screen Now Playing has a "…" button with the same menu as a song row, and the artist and album names under the title open their pages.

### Changed
- The sign-in screen explains how to get a verification code if the prompt doesn’t appear.
- Uploaded songs play as they download and count toward the media cache limit. Seeks fetch only the ranges they need when the server supports them. Otherwise Lyra reads ahead and caches the intervening audio. Lyra prebuffers the next song after an upload too.

### Fixed
- If an upload link expires during playback or a seek, Lyra requests a fresh link once and resumes at the same byte.
- Uploaded songs show their actual codec and ALAC bit depth. Damaged packets preserve playback position, and sustained corruption shows a playback error.
- Lyra skips catalog lyrics, favourite actions, and lossless upgrades for uploads without a catalog match.
- The README and this changelog said Lyra scrobbles to Last.fm. It doesn't yet: the Last.fm code in `lyra-scrobble` isn't used by the app.
- Unreleased and unavailable songs are dimmed and skipped during playback and downloads. Upcoming songs show their release date when known.
- Shuffle now picks a random first song and stays on when you select a song. Play on an album or playlist restores the listed order.
- The GNOME dock can match Lyra to its name and icon even when the desktop session cannot find the launcher on its PATH.
- The computer no longer suspends on its own while a song is playing. The screen still turns off and locks as usual, and choosing Suspend or closing the lid still works. This covers GNOME, KDE Plasma, Xfce and systemd's idle action.
- Library songs whose album was re-released by its label play again. Lyra used the song's original catalog id, which Apple removes, instead of the id of the current release.

## [0.3.0] - 2026-12-16

### Added
- The play button on album, playlist and station cards plays the item instead of opening it. Albums and playlists you have not opened yet load first. Play and Shuffle in their context menus now work too.
- Lyra pauses when the output it is playing on is unplugged, such as wired or Bluetooth headphones or a USB DAC, and shows which output was disconnected. Press play to continue from the same spot on the output that is available.
- Each recent search has a button that removes it.
- The README has a roadmap of planned features.

### Changed
- Songs start sooner. Lyra decrypts and decodes audio as it downloads instead of waiting for each whole fragment, and it loads the track license after the first seconds are buffered.
- The next track starts downloading once the current one has 30 seconds buffered. Previous, repeat and replaying a recent song reuse the track lookup instead of asking Apple again.
- Playback uses less CPU and memory. The decoder wakes 25 times a second instead of 500, Lyra buffers about a minute of audio ahead instead of up to 32 MiB, and it skips lyric updates while the lyrics are hidden.
- With no output chosen in Settings, Lyra follows the system default output, including when it changes in the middle of a song.
- Recent searches are saved when you open or play a result, not only when you press Enter.
- Lyra has a new app icon.

### Fixed
- Lyra could play to two PipeWire outputs at once.
- A slow PipeWire no longer delays the start of a song when an output is chosen in Settings.
- The README no longer says that downloads play offline or that the app has an exclusive DAC mode.

## [0.2.0] - 2026-12-16

### Added
- In-app updates. Settings has a Software update card that shows your version, checks GitHub for a newer release (at launch and twice a day, or with Check now), and installs it: the AppImage replaces itself and a one-line install reinstalls into the same folder, both after checking the download against the release's SHA256SUMS. Restart Lyra from the card to use the new version. Builds that can't replace themselves (from source, a package manager, or a read-only folder) link to the release instead. Automatic checks can be turned off.

### Changed
- One sign-in: the Apple ID sign-in now covers playback, your library and lossless. Settings shows a single Apple Music account card at the top, which also downloads the FairPlay libraries when they are missing.
- Playing without a FairPlay session says to sign in with your Apple ID in Settings instead of a generic "not signed in" error, and no longer retries a refused lossless stream as AAC. Thanks to SebastianS2502 (#1).

### Removed
- The web sign-in fallback (`lyra-signin`) and its WebKitGTK/GTK build dependencies.

## [0.1.0] - 2026-12-15

### Added
- Native Linux Apple Music desktop client in Rust with a GPU-accelerated [Rune](https://github.com/anomalyco/rune) UI (`lyra-app`), Light/Dark/System themes, MiniPlayer modes, and responsive sidebar.
- Full Apple Music catalog and library support (`lyra-apple`): Home, New, Radio (including live stations), Search, Library (Recently Added, Artists, Albums, Songs, Made for You, Downloaded), Favorite Songs, playlist creation/management, and synchronized word-by-word TTML lyrics.
- Pure-Rust FairPlay driver (`lyra-fairplay`) loading Apple's Android libraries via libhybris for in-process Apple ID + 2FA sign-in, playback leases, key contexts, and CBCS sample decryption.
- Hi-Res Lossless ALAC playback up to 24-bit/192 kHz directly to PipeWire (`lyra-audio`, `lyra-stream`, `lyra-player`), with an audio output picker listing playable sinks and optional exclusive mode.
- Adaptive streaming quality: starts on 256 kbps AAC on slow links and upgrades to lossless when bandwidth recovers, or steps down seamlessly mid-track without stalling, with next-track prefetching.
- Encrypted media caching and offline track/album/playlist downloads with instant cached startup views.
- Guided first-run setup screen that automatically downloads and SHA-256-verifies Apple's FairPlay libraries with live progress.
- Linux desktop integration: MPRIS2 D-Bus media controls (`lyra-mpris`), system tray controls, 10-band equalizer, and fallback WebKitGTK sign-in helper (`lyra-signin`).
- One-line installer (`install.sh`), portable AppImage, release tarball with desktop integration, and automated CI/release verification.
