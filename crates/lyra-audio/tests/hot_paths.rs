//! Run on Linux with `cargo test --release -p lyra-audio --test hot_paths -- --ignored --nocapture`.
use lyra_audio::{Decoder, PacketSource};
use lyra_stream::catalog::Song;
use lyra_stream::cbcs::decrypt_fragment;
use lyra_stream::fmp4::{Fragment, Init, Reader, Sample, Tenc};
use lyra_stream::hls::{AlacVariant, CbcsMedia};
use lyra_stream::stream::{AudioStream, Download, Selected, Track};
use lyra_stream::{Result, SampleDecryptor};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, Instant};
use symphonia::core::{
    formats::{TrackType, probe::Hint},
    io::MediaSourceStream,
};

#[derive(Clone, Copy, Default)]
struct Heap {
    calls: usize,
    live: isize,
    peak: isize,
}

thread_local! {
    static HEAP: Cell<Option<Heap>> = const { Cell::new(None) };
}

fn record(calls: usize, change: isize) {
    let _ = HEAP.try_with(|heap| {
        if let Some(mut stats) = heap.get() {
            stats.calls += calls;
            stats.live += change;
            stats.peak = stats.peak.max(stats.live);
            heap.set(Some(stats));
        }
    });
}

struct MeasuredAllocator;

// SAFETY: Each method forwards its allocator contract to System unchanged.
unsafe impl GlobalAlloc for MeasuredAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            record(1, layout.size() as isize);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        record(0, -(layout.size() as isize));
        unsafe { System.dealloc(p, layout) };
    }

    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let p = unsafe { System.realloc(p, layout, size) };
        if !p.is_null() {
            record(1, size as isize - layout.size() as isize);
        }
        p
    }
}

#[global_allocator]
static ALLOCATOR: MeasuredAllocator = MeasuredAllocator;

fn cpu_ns() -> u64 {
    // Finish the current scheduler timeslice so even a short run is accounted for.
    std::thread::sleep(Duration::from_millis(1));
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}

fn measure(name: &str, iterations: usize, mut run: impl FnMut()) {
    run();
    let mut wall = [0.0; 5];
    let mut cpu = [0.0; 5];
    for (wall_us, cpu_us) in wall.iter_mut().zip(&mut cpu) {
        let start_cpu = cpu_ns();
        let start = Instant::now();
        for _ in 0..iterations {
            run();
        }
        *wall_us = start.elapsed().as_secs_f64() * 1e6 / iterations as f64;
        *cpu_us = (cpu_ns() - start_cpu) as f64 / (1000 * iterations) as f64;
    }
    wall.sort_by(f64::total_cmp);
    cpu.sort_by(f64::total_cmp);
    HEAP.set(Some(Heap::default()));
    run();
    let heap = HEAP.replace(None).unwrap();
    println!(
        "{name}: {:.2} us CPU, {:.2} us wall, {} alloc/realloc, {} peak live heap bytes",
        cpu[2], wall[2], heap.calls, heap.peak
    );
}

const SAMPLE_COUNT: usize = 128;
const SAMPLE_BYTES: usize = 16 << 10;
const SAMPLE_DURATION: u32 = 4096;
const PAYLOAD_BYTES: usize = SAMPLE_COUNT * SAMPLE_BYTES;

struct InPlace;

impl SampleDecryptor for InPlace {
    fn open_key(&mut self, _: &str, _: &str) -> Result<()> {
        Ok(())
    }

    // Isolate the copy/allocation cost from the platform implementation of AES.
    fn decrypt(&mut self, data: &mut [u8]) -> Result<()> {
        for byte in black_box(data) {
            *byte ^= 0xa5;
        }
        Ok(())
    }
}

fn fragment() -> Fragment {
    Fragment {
        sequence: 1,
        decode_time: 0,
        sample_description_index: 1,
        data: vec![0; PAYLOAD_BYTES],
        samples: (0..SAMPLE_COUNT)
            .map(|i| Sample {
                range: i * SAMPLE_BYTES..(i + 1) * SAMPLE_BYTES,
                duration: SAMPLE_DURATION,
                iv: Vec::new(),
                subsamples: Vec::new(),
            })
            .collect(),
    }
}

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    bytes.extend_from_slice(kind);
    bytes.extend_from_slice(body);
    bytes
}

fn fragment_bytes() -> Vec<u8> {
    let moof = |offset: u32| {
        let mut words = vec![0x301, SAMPLE_COUNT as u32, offset];
        for _ in 0..SAMPLE_COUNT {
            words.push(SAMPLE_DURATION);
            words.push(SAMPLE_BYTES as u32);
        }
        let trun: Vec<_> = words.into_iter().flat_map(u32::to_be_bytes).collect();
        let tfhd = mp4_box(b"tfhd", &[0, 2, 0, 0, 0, 0, 0, 1]);
        mp4_box(
            b"moof",
            &mp4_box(b"traf", &[tfhd, mp4_box(b"trun", &trun)].concat()),
        )
    };
    [
        moof(moof(0).len() as u32 + 8),
        mp4_box(b"mdat", &vec![0; PAYLOAD_BYTES]),
    ]
    .concat()
}

fn clear_sample_tables(bytes: &mut [u8]) {
    let mut pos = 0;
    while pos + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        if size < 8 || pos + size > bytes.len() {
            break;
        }
        let typ = [
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ];
        let body = &mut bytes[pos + 8..pos + size];
        match &typ {
            b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => clear_sample_tables(body),
            b"stsz" if body.len() >= 12 => body[8..12].fill(0),
            b"stts" | b"stsc" | b"stco" | b"co64" if body.len() >= 8 => body[4..8].fill(0),
            _ => {}
        }
        pos += size;
    }
}

fn loopback_fixture() -> (Vec<u8>, usize) {
    let fixture = include_bytes!("fixtures/192000-24.m4a").as_slice();
    let (reader, _) = Reader::new(fixture).unwrap();
    let init_len = reader.position() as usize;
    let mut init = fixture[..init_len].to_vec();
    // The m4a fixture is unfragmented: its moov sample tables still point at
    // the fixture's own mdat (and its first frame is 10031 bytes). Clear them
    // so the parsed init has no index and the synthetic fragment is read.
    clear_sample_tables(&mut init);
    ([init, fragment_bytes()].concat(), init_len)
}

struct ShortReads<'a>(&'a [u8]);

impl Read for ShortReads<'_> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        let len = dst.len().min(8192);
        self.0.read(&mut dst[..len])
    }
}

#[test]
#[ignore = "release microbenchmark"]
fn stream_hot_paths() {
    for skip in [0, 9] {
        let init = Init {
            tenc: Some(Tenc {
                crypt_blocks: 1,
                skip_blocks: skip,
                per_sample_iv_size: 0,
                constant_iv: vec![0; 16],
                kid: [0; 16],
            }),
            ..Default::default()
        };
        let mut frag = fragment();
        measure(&format!("decrypt 2 MiB, 1:{skip}"), 400, || {
            decrypt_fragment(&mut InPlace, &init, &mut frag).unwrap();
            black_box(&frag.data);
        });
    }

    let input = fragment_bytes();
    let init = Init {
        track_id: 1,
        default_sample_duration: 4096,
        ..Default::default()
    };
    measure("parse 2 MiB fMP4, 128 samples", 600, || {
        let mut reader = Reader::resume(ShortReads(&input), init.clone(), 0);
        black_box(reader.next_fragment().unwrap().unwrap());
    });
}

struct RepeatPackets {
    packets: Arc<[Vec<u8>]>,
    index: usize,
}

impl PacketSource for RepeatPackets {
    fn next_packet(
        &mut self,
    ) -> std::result::Result<Option<Vec<u8>>, Box<dyn std::error::Error + Send + Sync>> {
        let packet = self.packets[self.index].clone();
        self.index = (self.index + 1) % self.packets.len();
        Ok(Some(packet))
    }
}

#[test]
#[ignore = "release microbenchmark"]
fn decode_throughput() {
    for (label, fixture) in [
        (
            "ALAC 192/24",
            include_bytes!("fixtures/192000-24.m4a").as_slice(),
        ),
        (
            "ALAC 44.1/16",
            include_bytes!("fixtures/44100-16.m4a").as_slice(),
        ),
        (
            "AAC 44.1",
            include_bytes!("fixtures/aac-44100.m4a").as_slice(),
        ),
    ] {
        let mut reader = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                MediaSourceStream::new(Box::new(Cursor::new(fixture)), Default::default()),
                Default::default(),
                Default::default(),
            )
            .unwrap();
        let track = reader.default_track(TrackType::Audio).unwrap();
        let config = track
            .codec_params
            .as_ref()
            .unwrap()
            .audio()
            .unwrap()
            .extra_data
            .clone()
            .unwrap();
        let id = track.id;
        let mut packets = Vec::new();
        while let Some(packet) = reader.next_packet().unwrap() {
            if packet.track_id == id {
                packets.push(packet.data.into_vec());
            }
        }
        let packet_count = packets.len();
        let source = Box::new(RepeatPackets {
            packets: packets.into(),
            index: 0,
        });
        let mut decoder = if label.starts_with("ALAC") {
            Decoder::alac(&config, source)
        } else {
            Decoder::aac(&config, source)
        }
        .unwrap();
        measure(
            &format!("decode {label}, {packet_count} packets"),
            2500,
            || {
                for _ in 0..packet_count {
                    black_box(decoder.next_block().unwrap().unwrap());
                }
            },
        );
    }
}

#[test]
fn loopback_fixture_is_fragmented() {
    let (bytes, init_len) = loopback_fixture();
    let (mut reader, init) = Reader::new(bytes.as_slice()).unwrap();
    assert_eq!(reader.position() as usize, init_len);
    assert!(init.index.is_none());
    let fragment = reader.next_fragment().unwrap().unwrap();
    assert_eq!(fragment.samples.len(), SAMPLE_COUNT);
    assert_eq!(fragment.data.len(), PAYLOAD_BYTES);
    for sample in &fragment.samples {
        assert_eq!(sample.range.end - sample.range.start, SAMPLE_BYTES);
        assert_eq!(sample.duration, SAMPLE_DURATION);
    }
}

#[test]
#[ignore = "release microbenchmark"]
fn loopback_stream() {
    const ITERATIONS: usize = 60;
    let (bytes, init_len) = loopback_fixture();
    let body_len = bytes.len();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let header =
        format!("HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n");
    let server = std::thread::spawn(move || {
        for socket in listener.incoming().take(2 * (5 * ITERATIONS + 2)) {
            let mut socket = socket.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.write_all(header.as_bytes()).unwrap();
            // The first-packet benchmark drops the stream while the rest of
            // the body is still in flight. The full-download case checks size.
            if let Err(e) = socket.write_all(&bytes) {
                assert!(
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::BrokenPipe
                    ),
                    "{e}"
                );
            }
        }
    });

    let track = Track {
        song: Song {
            id: "1".into(),
            name: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms: 2500,
            enhanced_hls: None,
            audio_traits: Vec::new(),
        },
        variant: Selected::Alac(AlacVariant {
            url: url.clone(),
            rate: 192_000,
            bits: 24,
        }),
        media: Some(CbcsMedia {
            file_url: url.clone(),
            key_uris: vec![String::new()],
            durations: vec![2.5],
            ranges: vec![(init_len as u64, (body_len - init_len) as u64)],
            init_range: Some((0, init_len as u64)),
        }),
        aac: None,
    };
    let agent = lyra_stream::Agent::new_with_defaults();
    measure("download 2 MiB over loopback", ITERATIONS, || {
        let mut download = Download::start(agent.clone(), url.clone(), 0).unwrap();
        let mut dst = [0u8; 8192];
        let mut received = 0;
        loop {
            let n = download.read(&mut dst).unwrap();
            if n == 0 {
                break;
            }
            black_box(&dst[..n]);
            received += n;
        }
        assert_eq!(received, body_len);
    });
    measure("open stream and get first packet", ITERATIONS, || {
        let mut stream = AudioStream::open(&agent, &track, InPlace, 0.0).unwrap();
        let packet = stream.next_packet().unwrap().unwrap();
        assert_eq!(black_box(&packet).len(), SAMPLE_BYTES);
    });
    server.join().unwrap();
}
