// one recording session at a time, each channel writes its own csv

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// checked in hot event handlers before touching any lock
pub static TICKS_ON: AtomicBool = AtomicBool::new(false);
pub static PACKETS_ON: AtomicBool = AtomicBool::new(false);
pub static CHUNKS_ON: AtomicBool = AtomicBool::new(false);
pub static PLAYERS_ON: AtomicBool = AtomicBool::new(false);
pub static ENTITIES_ON: AtomicBool = AtomicBool::new(false);

// per-tick counters, drained by the tick handler
pub static PKT_IN: AtomicU64 = AtomicU64::new(0);
pub static PKT_OUT: AtomicU64 = AtomicU64::new(0);
pub static PKT_OUT_BYTES: AtomicU64 = AtomicU64::new(0);
pub static CHUNK_LOADS: AtomicU64 = AtomicU64::new(0);
pub static CHUNK_SAVES: AtomicU64 = AtomicU64::new(0);
pub static CHUNK_SENDS: AtomicU64 = AtomicU64::new(0);

pub static SESSION: Mutex<Option<Session>> = Mutex::new(None);

// Five minutes of always-on tick history for /pulse tps.
pub struct LiveWindow {
    pub ring: [f32; 6000],
    pub len: usize,
    pub next: usize,
}

pub static LIVE: Mutex<LiveWindow> = Mutex::new(LiveWindow {
    ring: [0.0; 6000],
    len: 0,
    next: 0,
});

impl LiveWindow {
    pub fn push(&mut self, ms: f32) {
        self.ring[self.next] = ms;
        self.next = (self.next + 1) % self.ring.len();
        if self.len < self.ring.len() {
            self.len += 1;
        }
    }

    pub fn stats_for(&self, ticks: usize) -> Option<TickStats> {
        if self.len == 0 {
            return None;
        }
        let take = ticks.min(self.len);
        let start = (self.next + self.ring.len() - take) % self.ring.len();
        let mut v = Vec::with_capacity(take);
        for offset in 0..take {
            v.push(self.ring[(start + offset) % self.ring.len()]);
        }
        Some(TickStats::from_unsorted(&mut v))
    }
}

pub struct TickStats {
    pub count: usize,
    pub mean: f32,
    pub p50: f32,
    pub p95: f32,
    pub p99: f32,
    pub max: f32,
}

impl TickStats {
    pub fn from_unsorted(v: &mut [f32]) -> Self {
        v.sort_by(|a, b| a.total_cmp(b));
        let n = v.len();
        let at = |p: usize| v[(n * p / 100).min(n - 1)];
        Self {
            count: n,
            mean: v.iter().sum::<f32>() / n as f32,
            p50: at(50),
            p95: at(95),
            p99: at(99),
            max: v[n - 1],
        }
    }

    pub fn line(&self) -> String {
        format!(
            "mean {:.2}ms | p50 {:.2}ms | p95 {:.2}ms | p99 {:.2}ms | max {:.2}ms ({} ticks)",
            self.mean, self.p50, self.p95, self.p99, self.max, self.count
        )
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Channel {
    Ticks,
    Packets,
    Chunks,
    Players,
    Entities,
}

impl Channel {
    pub const ALL: [Channel; 5] = [
        Channel::Ticks,
        Channel::Packets,
        Channel::Chunks,
        Channel::Players,
        Channel::Entities,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Channel::Ticks => "ticks",
            Channel::Packets => "packets",
            Channel::Chunks => "chunks",
            Channel::Players => "players",
            Channel::Entities => "entities",
        }
    }

    pub fn parse(s: &str) -> Option<Channel> {
        Self::ALL.into_iter().find(|c| c.name() == s)
    }

    fn switch(self) -> &'static AtomicBool {
        match self {
            Channel::Ticks => &TICKS_ON,
            Channel::Packets => &PACKETS_ON,
            Channel::Chunks => &CHUNKS_ON,
            Channel::Players => &PLAYERS_ON,
            Channel::Entities => &ENTITIES_ON,
        }
    }
}

pub struct Session {
    pub dir: String,
    pub channels: Vec<Channel>,
    pub started_unix: u64,
    pub started_at: Instant,
    pub start_tick: i32,
    pub last_tick: i32,
    pub timeout_seconds: Option<u64>,

    pub ticks_csv: Option<BufWriter<File>>,
    pub packets_csv: Option<BufWriter<File>>,
    pub chunks_csv: Option<BufWriter<File>>,
    pub players_csv: Option<BufWriter<File>>,
    pub entities_csv: Option<BufWriter<File>>,

    pub durations_ms: Vec<f32>,
    pub over_budget: u64,
    pub worst: Vec<(i32, f32)>,
    pub pkt_in_total: u64,
    pub pkt_out_total: u64,
    pub pkt_out_bytes: u64,
    pub pkt_types_out: HashMap<String, u64>,
    pub chunk_totals: (u64, u64, u64),
    pub joins: u32,
    pub leaves: u32,
    pub entity_task: Option<u32>,
    pub timeout_task: Option<u32>,
}

impl Session {
    pub fn begin(
        data_folder: &str,
        channels: Vec<Channel>,
        tick: i32,
        timeout_seconds: Option<u64>,
    ) -> Result<Session, String> {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let dir = format!("{data_folder}/session-{stamp}");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let open = |name: &str, header: &str| -> Result<BufWriter<File>, String> {
            let mut writer = BufWriter::new(
                File::create(format!("{dir}/{name}")).map_err(|error| error.to_string())?,
            );
            writeln!(writer, "{header}").map_err(|error| error.to_string())?;
            Ok(writer)
        };

        let has = |c: Channel| channels.contains(&c);

        let session = Session {
            ticks_csv: has(Channel::Ticks)
                .then(|| open("ticks.csv", "tick,nanos"))
                .transpose()?,
            packets_csv: has(Channel::Packets)
                .then(|| open("packets.csv", "tick,in,out,out_bytes"))
                .transpose()?,
            chunks_csv: has(Channel::Chunks)
                .then(|| open("chunks.csv", "tick,loads,saves,sends"))
                .transpose()?,
            players_csv: has(Channel::Players)
                .then(|| open("players.csv", "unix_ms,event,name"))
                .transpose()?,
            entities_csv: has(Channel::Entities)
                .then(|| open("entities.csv", "tick,world,entities"))
                .transpose()?,
            dir,
            channels,
            started_unix: stamp,
            started_at: Instant::now(),
            start_tick: tick,
            last_tick: tick,
            timeout_seconds,
            durations_ms: Vec::new(),
            over_budget: 0,
            worst: Vec::new(),
            pkt_in_total: 0,
            pkt_out_total: 0,
            pkt_out_bytes: 0,
            pkt_types_out: HashMap::new(),
            chunk_totals: (0, 0, 0),
            joins: 0,
            leaves: 0,
            entity_task: None,
            timeout_task: None,
        };

        for c in &session.channels {
            c.switch().store(true, Ordering::Release);
        }
        Ok(session)
    }

    pub fn note_worst(&mut self, tick: i32, ms: f32) {
        self.worst.push((tick, ms));
        self.worst.sort_by(|a, b| b.1.total_cmp(&a.1));
        self.worst.truncate(5);
    }

    pub fn elapsed_seconds(&self) -> f32 {
        self.started_at.elapsed().as_secs_f32()
    }

    pub fn finish(mut self) -> String {
        for c in Channel::ALL {
            c.switch().store(false, Ordering::Release);
        }

        for w in [
            &mut self.ticks_csv,
            &mut self.packets_csv,
            &mut self.chunks_csv,
            &mut self.players_csv,
            &mut self.entities_csv,
        ]
        .into_iter()
        .flatten()
        {
            let _ = w.flush();
        }

        let seconds = self.elapsed_seconds();
        let ticks = (self.last_tick - self.start_tick).max(0);
        let mut report = String::new();
        report.push_str(&format!(
            "pulse session report\nstarted unix {}, ran {:.0}s ({} ticks)\nchannels: {}\n\n",
            self.started_unix,
            seconds,
            ticks,
            self.channels
                .iter()
                .map(|c| c.name())
                .collect::<Vec<_>>()
                .join(",")
        ));

        let mut digest = format!("session over, ran {seconds:.0}s.");

        if !self.durations_ms.is_empty() {
            let stats = TickStats::from_unsorted(&mut self.durations_ms);
            report.push_str(&format!("ticks: {}\n", stats.line()));
            report.push_str(&format!("over 50ms budget: {}\n", self.over_budget));
            for (tick, ms) in &self.worst {
                report.push_str(&format!("  worst: tick {tick} took {ms:.1}ms\n"));
            }
            digest.push_str(&format!(" {}", stats.line()));
        }

        if self.channels.contains(&Channel::Packets) {
            report.push_str(&format!(
                "\npackets: {} in ({:.1}/s), {} out ({:.1}/s), {:.1} MiB out\n",
                self.pkt_in_total,
                self.pkt_in_total as f32 / seconds.max(0.001),
                self.pkt_out_total,
                self.pkt_out_total as f32 / seconds.max(0.001),
                self.pkt_out_bytes as f64 / 1_048_576.0
            ));
            let mut types: Vec<_> = self.pkt_types_out.iter().collect();
            types.sort_by(|a, b| b.1.cmp(a.1));
            for (name, count) in types.iter().take(10) {
                report.push_str(&format!("  {name}: {count}\n"));
            }
        }

        if self.channels.contains(&Channel::Chunks) {
            let (l, s, snd) = self.chunk_totals;
            report.push_str(&format!(
                "\nchunks: {l} loaded ({:.1}/s), {s} saved ({:.1}/s), {snd} sent ({:.1}/s)\n",
                l as f32 / seconds.max(0.001),
                s as f32 / seconds.max(0.001),
                snd as f32 / seconds.max(0.001)
            ));
        }

        if self.channels.contains(&Channel::Players) {
            report.push_str(&format!(
                "\nplayers: {} joins, {} leaves\n",
                self.joins, self.leaves
            ));
        }

        let _ = fs::write(format!("{}/report.txt", self.dir), &report);
        digest.push_str(&format!(" full report: {}/report.txt", self.dir));
        digest
    }
}
