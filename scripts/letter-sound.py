#!/usr/bin/env python3
"""Makes crates/lyra-app/assets/sounds/letter.mp3, the sound of the envelope and its letter.

Usage: uv run --with numpy scripts/letter-sound.py   (needs ffmpeg)

Every sound is computed here, so nothing in it is anyone else's. The times follow the animation in
crates/lyra-app/src/ui/support.rs, from when the envelope comes up.
"""
import pathlib
import subprocess

import numpy as np

RATE = 48_000
OUT = pathlib.Path(__file__).parent.parent / "crates/lyra-app/assets/sounds/letter.mp3"
rng = np.random.default_rng(8)
mix = np.zeros((int(RATE * 3.6), 2))


def add(at, sound, gain, pan=0.0):
    start = int(at * RATE)
    left, right = np.cos((pan + 1) * np.pi / 4), np.sin((pan + 1) * np.pi / 4)
    mix[start : start + len(sound)] += gain * sound[:, None] * [left, right]


def noise(seconds, low, high):
    """Noise between two frequencies, each a number or one value per moment."""
    n = int(seconds * RATE)
    size, hop = 1024, 256
    window = np.hanning(size)
    out = np.zeros(n + size)
    freqs = np.fft.rfftfreq(size, 1 / RATE)
    low, high = (np.broadcast_to(np.interp(np.linspace(0, 1, n), np.linspace(0, 1, np.size(x)), np.atleast_1d(x)), n) for x in (low, high))
    for i in range(0, n, hop):
        center, width = np.sqrt(low[i] * high[i]), np.log2(high[i] / low[i]) / 2
        shape = np.exp(-((np.log2(np.maximum(freqs, 1) / center) / width) ** 2))
        out[i : i + size] += np.fft.irfft(np.fft.rfft(rng.standard_normal(size)) * shape) * window
    out = out[:n]
    return out / np.abs(out).max()


def swell(n, peak, power=2.0):
    """Rises to 1 at `peak`, a share of the length, and falls again."""
    x = np.linspace(0, 1, n)
    return np.where(x < peak, x / peak, (1 - x) / (1 - peak)) ** power


def paper(seconds, grains, low, high):
    """Paper: many tiny crackles over a soft rustle."""
    n = int(seconds * RATE)
    out = 0.25 * noise(seconds, low, high) * swell(n, 0.35, 1.5)
    for at in rng.beta(2, 2.6, grains) * (seconds - 0.03):
        length = rng.uniform(0.004, 0.02)
        grain = noise(length, low * rng.uniform(1, 1.6), high)
        i = int(at * RATE)
        out[i : i + len(grain)] += rng.uniform(0.1, 0.7) * grain * np.exp(-np.linspace(0, 6, len(grain)))
    return out / np.abs(out).max()


def bell(freq, seconds=1.5):
    """A music box note."""
    t = np.arange(int(seconds * RATE)) / RATE
    parts = [(1, 1.0, 3.2), (2.0, 0.22, 5.0), (3.01, 0.12, 8.0), (5.4, 0.05, 14.0)]
    out = sum(a * np.sin(2 * np.pi * freq * k * t) * np.exp(-d * t) for k, a, d in parts)
    return out * np.minimum(t / 0.004, 1) * np.minimum((seconds - t) / 0.2, 1)


# The envelope lands.
t = np.arange(int(0.16 * RATE)) / RATE
add(0.05, np.sin(2 * np.pi * (150 * t - 180 * t**2)) * np.exp(-t * 32) * np.minimum(t / 0.003, 1), 0.30)
add(0.04, paper(0.2, 14, 1200, 5000), 0.10)
# Its flap turns up, 0.8 s in.
add(0.78, paper(0.5, 70, 1500, 9000), 0.24)
# It drops away from 1.42 s, and the letter comes out and grows.
whoosh = noise(0.75, np.array([500, 1300, 350]), np.array([1500, 4200, 900]))
add(1.30, whoosh * swell(len(whoosh), 0.45), 0.20)
add(1.40, paper(0.4, 30, 1800, 9000), 0.10)
# The letter is there.
for i, (freq, pan) in enumerate([(523.25, -0.4), (659.26, 0.3), (783.99, -0.2), (1046.5, 0.4), (1318.5, 0.0)]):
    add(1.62 + 0.085 * i, bell(freq), 0.13 if i < 4 else 0.10, pan)

# A small room.
wet = np.zeros_like(mix)
for delay, gain in [(0.029, 0.30), (0.041, 0.25), (0.067, 0.19), (0.097, 0.13), (0.149, 0.08)]:
    d = int(delay * RATE)
    wet[d:] += gain * mix[:-d, ::-1]
mix += 0.6 * wet
mix[-RATE // 4 :] *= np.linspace(1, 0, RATE // 4)[:, None]
# Well below the level of music.
mix *= 10 ** (-15 / 20) / np.abs(mix).max()

OUT.parent.mkdir(exist_ok=True)
subprocess.run(
    ["ffmpeg", "-y", "-loglevel", "error", "-f", "f32le", "-ar", str(RATE), "-ac", "2", "-i", "-",
     "-codec:a", "libmp3lame", "-b:a", "96k", "-map_metadata", "-1", str(OUT)],
    input=mix.astype("<f4").tobytes(),
    check=True,
)
print(f"{OUT.stat().st_size // 1024} KiB")
