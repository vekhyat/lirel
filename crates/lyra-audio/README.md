# lyra-audio

Native Rust playback for Apple Music lossless streams and local stereo ALAC,
AAC and WAV files. Symphonia decodes on a worker thread. A bounded ring buffer
feeds signed 32-bit stereo PCM to a native PipeWire stream. The Lirel desktop
app uses this library through `lyra-player`.

## Run

Install PipeWire development headers, pkg-config and libclang for the Rust
bindings (`libpipewire-0.3-dev libclang-dev pkg-config` on Debian).

```sh
cargo build --locked --release -p lyra-audio
target/release/lyra-audio --check song.m4a
target/release/lyra-audio song.m4a next.m4a
target/release/lyra-audio --exclusive --target NODE song.m4a
```

## Apple Music

```sh
target/release/lyra-audio --apple SONG_ID            # up to 24-bit/192 kHz
target/release/lyra-audio --apple SONG_ID --standard # up to 48 kHz
target/release/lyra-audio --check --apple SONG_ID --start 60
```

[`lyra-stream`](../lyra-stream) looks the song up in the catalog and picks the
ALAC variant. It downloads the fMP4 on its own thread and decrypts each sample.
[`lyra-fairplay`](../lyra-fairplay) supplies the FairPlay keys and decryption
through Lirel's installed FairPlay runtime. It reuses the sign-in Lirel saved
and takes the shared FairPlay session lock, so quit Lirel first. A seek lands on the
first ALAC packet at or after the requested time. Starting FairPlay takes about
five seconds.

Use a PipeWire node name or object serial from `wpctl inspect DEVICE_ID`.
The default output is selected at track start when no target is specified.
`--check` only decodes. The library provides pause, resume, stop and wait.
Dropping the player stops playback and joins the two workers.

The player requests the source rate, disables stream resampling and remixing,
and does no software gain or EQ. It never forces the system clock. If a device
is busy or incompatible the stream can fail. Exclusive mode requests a private
link and never falls back to shared mode. A matching rate alone cannot establish
bit-perfect hardware output. System volume, effects, and the sink can still
change samples.

## Transitions and sample rates

The playback engine supports gapless handoff, crossfade and AutoMix. On shared
output, a processed transition joins tracks at different sample rates by
band-limited converting the incoming track to the active output rate for the
overlap and the rest of that track. The output therefore stays on one rate; the
reported song quality still describes the track's native stream quality, not
the converted PCM sent during that transition. Same-rate tracks are not
converted. Exclusive output keeps same-rate crossfade/AutoMix but switches at
the track boundary for different rates; bit-perfect output bypasses all mixing
and keeps the untouched native stream. Channel layouts are never remapped, and
gapless/same-album-preserved transitions stay bit-exact.

## Verify

`cargo test --locked -p lyra-audio` checks the decoded samples against two
synthetic stereo ramps, including a 33-frame final packet. The fixtures span
the full signed range. **Do not play the test ramps through headphones.**

To run the transport test, set `LYRA_SILENT_FILE` to a stereo file containing
at least three seconds of silence and `LYRA_TEST_TARGET` to a dedicated node.
Run `cargo test -p lyra-audio --test transport -- --ignored`.

To verify every frame through a virtual PipeWire sink on Linux, run the following
from the workspace root with PipeWire, WirePlumber, Python 3 and D-Bus installed.

```sh
dbus-run-session -- python3 crates/lyra-audio/tests/monitor.py target/release/lyra-audio
```

The monitor check uses a private runtime directory and the WirePlumber policy
profile. It checks for missing, duplicated or changed samples and unexpected
silence between packets. It does not access the physical DAC.
