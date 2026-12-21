//! Temporary GPU search for a Fireside identity's security level.
//!
//! Runs the same proof-of-work as `fireside_identity::search` (leading zero bits of
//! `SHA-256(LEVEL_DOMAIN || public_key || counter_le)`) as a WGSL compute shader, and writes each
//! improvement straight into `identity.toml`. Every GPU hit is re-checked on the CPU with
//! `fireside_identity::security_level` before it's saved, so a shader bug can't corrupt anything.
//!
//! Two front ends share this: `gpu-identity [target-level]` (terminal) and `gpu-identity-gui`.
//! Fireside keeps the identity in memory and only sees the new level after a restart.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_identity::{Identity, security_level};
use wgpu::util::DeviceExt;

/// Must match `LEVEL_DOMAIN` in fireside-identity. The self-test catches any mismatch.
const LEVEL_DOMAIN: &[u8] = b"fireside/identity/level/v1";

const WORKGROUP: u32 = 256;
const PER_THREAD: u32 = 64;
const WORKGROUPS: u32 = 16384;
/// Counters per dispatch (2^28). The search base stays aligned to this, so the high 32 bits of
/// the counter are constant within a dispatch.
const BATCH: u64 = (WORKGROUP * PER_THREAD) as u64 * WORKGROUPS as u64;
const MAX_HITS: u32 = 1024;
/// Where a fresh GPU search starts, far away from the counters the in-app CPU search walks.
const DEFAULT_START: u64 = 1 << 62;
/// Level reported by the first dispatch, so it yields a handful of hits to check against the CPU.
const SELF_TEST_FLOOR: u32 = 24;

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];
const IV: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

/// Files the search reads and writes.
#[derive(Debug, Clone)]
pub struct Paths {
    pub identity: PathBuf,
    /// Next counter to try, so stopping and restarting doesn't redo work.
    pub progress: PathBuf,
}

impl Paths {
    /// Fireside's config directory, or `FIRESIDE_HOME` if set (same rules as the app).
    pub fn locate() -> anyhow::Result<Self> {
        let dir = match std::env::var_os("FIRESIDE_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => directories::ProjectDirs::from("", "", "Fireside")
                .context("no home directory")?
                .config_dir()
                .to_path_buf(),
        };
        Ok(Self { identity: dir.join("identity.toml"), progress: dir.join("gpu_search_from") })
    }

    pub fn load_identity(&self) -> anyhow::Result<Identity> {
        Identity::load(&self.identity).with_context(|| format!("loading {}", self.identity.display()))
    }
}

/// What a running [`search`] reports as it goes.
#[derive(Debug, Clone)]
pub enum Report {
    /// The GPU picked and its backend.
    Gpu(String),
    /// The first dispatch matched the CPU on this many hits.
    SelfTest(usize),
    /// A better level turned up and was saved to `identity.toml`.
    Improved { level: u8, counter: u64 },
    /// Sent after every dispatch (a few times a second).
    Progress { tried: u64, rate: f64 },
}

/// Searches on the GPU until the identity reaches `target` or `stop` is set, saving each
/// improvement as it's found. Returns the level reached.
pub fn search(paths: &Paths, target: u8, stop: &AtomicBool, mut report: impl FnMut(Report)) -> anyhow::Result<u8> {
    let id = paths.load_identity()?;
    let public_key = id.public_key();
    let mut best = id.security_level();
    let target = target.min(64);
    if best >= target {
        return Ok(best);
    }

    let gpu = Gpu::new(&public_key)?;
    report(Report::Gpu(gpu.name.clone()));

    let mut base = std::fs::read_to_string(&paths.progress)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_START);
    base -= base % BATCH;
    let started = Instant::now();
    let mut tried = 0u64;
    let mut last_save = Instant::now();
    let mut self_test = true;

    while best < target && !stop.load(Ordering::Relaxed) {
        let floor = if self_test { SELF_TEST_FLOOR } else { best as u32 + 1 };
        let hits = gpu.run(base, floor)?;

        if self_test {
            ensure!(!hits.is_empty(), "self-test: GPU found no level-{SELF_TEST_FLOOR} counters in 2^28 tries");
        }
        for &(gpu_level, counter) in &hits {
            let cpu_level = security_level(&public_key, counter);
            if cpu_level as u32 != gpu_level {
                bail!("GPU says counter {counter} is level {gpu_level} but the CPU says {cpu_level}; shader bug");
            }
            if cpu_level > best {
                best = save_improvement(&paths.identity, &public_key, counter)?.max(best);
                report(Report::Improved { level: best, counter });
            }
        }
        if self_test {
            report(Report::SelfTest(hits.len()));
            self_test = false;
        }

        base += BATCH;
        tried += BATCH;
        report(Report::Progress { tried, rate: tried as f64 / started.elapsed().as_secs_f64() });
        if last_save.elapsed() >= Duration::from_secs(30) {
            std::fs::write(&paths.progress, base.to_string())?;
            last_save = Instant::now();
        }
    }
    std::fs::write(&paths.progress, base.to_string())?;
    Ok(best)
}

/// Expected time to reach `level` at `rate` hashes/s. The search is memoryless, so this doesn't
/// shrink as it runs.
pub fn expected_secs(level: u8, rate: f64) -> Option<f64> {
    (rate > 0.0).then(|| 2f64.powi(level as i32) / rate)
}

/// Re-reads the identity file (to keep any nickname change) and adopts `counter` if it's better.
/// Returns the level now on disk.
fn save_improvement(path: &Path, public_key: &[u8; 32], counter: u64) -> anyhow::Result<u8> {
    let mut id = Identity::load(path)?;
    ensure!(id.public_key() == *public_key, "identity.toml now holds a different identity; stopping");
    if id.adopt_counter(counter) {
        id.save(path)?;
    }
    Ok(id.security_level())
}

pub fn human(secs: f64) -> String {
    match secs {
        s if s < 120.0 => format!("{s:.0}s"),
        s if s < 7200.0 => format!("{:.0}m", s / 60.0),
        s if s < 172800.0 => format!("{:.1}h", s / 3600.0),
        s => format!("{:.1}d", s / 86400.0),
    }
}

struct Gpu {
    name: String,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind_group: wgpu::BindGroup,
    params: wgpu::Buffer,
    results: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// Params with the per-identity constants filled in; the per-dispatch fields get patched.
    template: Vec<u32>,
}

// Params layout (u32 words).
const P_MID: usize = 0; // 8 words: SHA-256 state after the 14 constant rounds of block 1
const P_W: usize = 8; // 14 words: message words 0..14 of block 1
const P_W14: usize = 22; // high half of message word 14 (last two prefix bytes)
const P_BASE_LO: usize = 23;
const P_BASE_HI: usize = 24;
const P_FLOOR: usize = 25;
const P_PER_THREAD: usize = 26;
const P_LEN: usize = 27;

impl Gpu {
    fn new(public_key: &[u8; 32]) -> anyhow::Result<Self> {
        let mut prefix = LEVEL_DOMAIN.to_vec();
        prefix.extend_from_slice(public_key);
        ensure!(prefix.len() == 58, "the shader assumes a 58-byte prefix, got {}", prefix.len());
        let words: Vec<u32> = prefix[..56].chunks(4).map(|c| u32::from_be_bytes(c.try_into().unwrap())).collect();

        let mut template = vec![0u32; P_LEN];
        template[P_MID..P_MID + 8].copy_from_slice(&first_rounds(&words));
        template[P_W..P_W + 14].copy_from_slice(&words);
        template[P_W14] = (prefix[56] as u32) << 24 | (prefix[57] as u32) << 16;
        template[P_PER_THREAD] = PER_THREAD;

        let instance = wgpu::Instance::default();
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            ..Default::default()
        }))
        .context("no GPU adapter")?;
        let info = adapter.get_info();
        let name = format!("{} ({:?})", info.name, info.backend);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;

        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("level"),
            source: wgpu::ShaderSource::Wgsl(shader().into()),
        });
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("level"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        let params = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("params"),
            contents: bytemuck::cast_slice(&template),
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        });
        let results_size = (1 + MAX_HITS as u64 * 3) * 4;
        let results = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("results"),
            size: results_size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: results_size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: params.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 1, resource: results.as_entire_binding() },
            ],
        });
        Ok(Self { name, device, queue, pipeline, bind_group, params, results, readback, template })
    }

    /// Hashes counters `base..base + BATCH` and returns every `(level, counter)` with
    /// `level >= floor` (up to `MAX_HITS`).
    fn run(&self, base: u64, floor: u32) -> anyhow::Result<Vec<(u32, u64)>> {
        let mut params = self.template.clone();
        params[P_BASE_LO] = base as u32;
        params[P_BASE_HI] = (base >> 32) as u32;
        params[P_FLOOR] = floor;
        self.queue.write_buffer(&self.params, 0, bytemuck::cast_slice(&params));
        self.queue.write_buffer(&self.results, 0, bytemuck::bytes_of(&0u32));

        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.dispatch_workgroups(WORKGROUPS, 1, 1);
        }
        encoder.copy_buffer_to_buffer(&self.results, 0, &self.readback, 0, self.readback.size());
        self.queue.submit([encoder.finish()]);

        let slice = self.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |r| r.expect("map readback"));
        self.device.poll(wgpu::PollType::wait_indefinitely())?;
        let hits = {
            let data = slice.get_mapped_range().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let words: &[u32] = bytemuck::cast_slice(&data);
            let count = words[0].min(MAX_HITS) as usize;
            (0..count)
                .map(|i| {
                    let w = &words[1 + i * 3..4 + i * 3];
                    (w[0], (w[2] as u64) << 32 | w[1] as u64)
                })
                .collect()
        };
        self.readback.unmap();
        Ok(hits)
    }
}

/// SHA-256 state after rounds 0..14 of the first block, which only use the constant prefix.
fn first_rounds(w: &[u32]) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = IV;
    for t in 0..14 {
        let t1 = h
            .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
            .wrapping_add((e & f) ^ (!e & g))
            .wrapping_add(K[t])
            .wrapping_add(w[t]);
        let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22)).wrapping_add((a & b) ^ (a & c) ^ (b & c));
        (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
    }
    [a, b, c, d, e, f, g, h]
}

/// Generates the WGSL with all rounds unrolled.
///
/// Message layout (66 bytes): 58-byte prefix, then the counter little-endian. Block 1 holds the
/// prefix and counter bytes 0..6; block 2 holds counter bytes 6..8, the 0x80 pad and the length.
fn shader() -> String {
    let mut s = String::new();
    s.push_str(
        r#"
@group(0) @binding(0) var<storage, read> params: array<u32>;
@group(0) @binding(1) var<storage, read_write> results: array<atomic<u32>>;

fn rotr(x: u32, n: u32) -> u32 { return (x >> n) | (x << (32u - n)); }
fn bs0(x: u32) -> u32 { return rotr(x, 2u) ^ rotr(x, 13u) ^ rotr(x, 22u); }
fn bs1(x: u32) -> u32 { return rotr(x, 6u) ^ rotr(x, 11u) ^ rotr(x, 25u); }
fn ss0(x: u32) -> u32 { return rotr(x, 7u) ^ rotr(x, 18u) ^ (x >> 3u); }
fn ss1(x: u32) -> u32 { return rotr(x, 17u) ^ rotr(x, 19u) ^ (x >> 10u); }
fn ch(e: u32, f: u32, g: u32) -> u32 { return g ^ (e & (f ^ g)); }
fn maj(a: u32, b: u32, c: u32) -> u32 { return (a & b) | (c & (a | b)); }

fn level(lo: u32, hi: u32) -> u32 {
"#,
    );
    for (i, v) in "abcdefgh".chars().enumerate() {
        writeln!(s, "    var {v} = params[{}u];", P_MID + i).unwrap();
    }
    for i in 0..14 {
        writeln!(s, "    var w{i} = params[{}u];", P_W + i).unwrap();
    }
    writeln!(s, "    var w14 = params[{P_W14}u] | ((lo & 0xffu) << 8u) | ((lo >> 8u) & 0xffu);").unwrap();
    s.push_str("    var w15 = (((lo >> 16u) & 0xffu) << 24u) | ((lo >> 24u) << 16u) | ((hi & 0xffu) << 8u) | ((hi >> 8u) & 0xffu);\n");
    s.push_str("    var t1: u32;\n    var t2: u32;\n");
    rounds(&mut s, 14);
    for (i, v) in "abcdefgh".chars().enumerate() {
        writeln!(s, "    let s{i} = {v} + {:#010x}u;", IV[i]).unwrap();
    }
    for (i, v) in "abcdefgh".chars().enumerate() {
        writeln!(s, "    {v} = s{i};").unwrap();
    }
    s.push_str("    w0 = (((hi >> 16u) & 0xffu) << 24u) | ((hi >> 24u) << 16u) | 0x8000u;\n");
    for i in 1..15 {
        writeln!(s, "    w{i} = 0u;").unwrap();
    }
    s.push_str("    w15 = 528u;\n");
    rounds(&mut s, 0);
    s.push_str(
        r#"    let d0 = s0 + a;
    let d1 = s1 + b;
    if (d0 != 0u) { return countLeadingZeros(d0); }
    return 32u + countLeadingZeros(d1);
}
"#,
    );
    write!(
        s,
        r#"
@compute @workgroup_size({WORKGROUP})
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let per = params[{P_PER_THREAD}u];
    let floor = params[{P_FLOOR}u];
    let hi = params[{P_BASE_HI}u];
    let start = params[{P_BASE_LO}u] + gid.x * per;
    for (var i = 0u; i < per; i++) {{
        let lo = start + i;
        let lz = level(lo, hi);
        if (lz >= floor) {{
            let slot = atomicAdd(&results[0], 1u);
            if (slot < {MAX_HITS}u) {{
                atomicStore(&results[1u + slot * 3u], lz);
                atomicStore(&results[2u + slot * 3u], lo);
                atomicStore(&results[3u + slot * 3u], hi);
            }}
        }}
    }}
}}
"#
    )
    .unwrap();
    s
}

/// Emits rounds `from..64`, expanding the message schedule in a rolling 16-word window.
fn rounds(s: &mut String, from: usize) {
    for t in from..64 {
        let j = t % 16;
        if t >= 16 {
            writeln!(s, "    w{j} = ss1(w{}) + w{} + ss0(w{}) + w{j};", (t + 14) % 16, (t + 9) % 16, (t + 1) % 16).unwrap();
        }
        writeln!(s, "    t1 = h + bs1(e) + ch(e, f, g) + {:#010x}u + w{j};", K[t]).unwrap();
        s.push_str("    t2 = bs0(a) + maj(a, b, c);\n");
        s.push_str("    h = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2;\n");
    }
}
