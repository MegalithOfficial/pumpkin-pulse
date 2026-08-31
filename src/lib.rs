// pulse - performance recorder for pumpkin servers.
// /pulse start [channels] records, /pulse stop writes csvs + report, /pulse tps anytime.

mod bar;
mod commands;
mod monitor;
mod session;

use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use pumpkin_plugin_api::events::packet::{PacketReceivedEvent, PacketSentEvent};
use pumpkin_plugin_api::events::player::{PlayerJoinEvent, PlayerLeaveEvent};
use pumpkin_plugin_api::events::server::ServerTickEndEvent;
use pumpkin_plugin_api::events::world::{ChunkLoadEvent, ChunkSaveEvent, ChunkSendEvent};
use pumpkin_plugin_api::events_wit::{
    ChunkLoadEventData, ChunkSaveEventData, ChunkSendEventData, EventPriority,
    PacketReceivedEventData, PacketSentEventData, PlayerJoinEventData, PlayerLeaveEventData,
    ServerTickEndEventData,
};
use pumpkin_plugin_api::permission::{Permission, PermissionDefault, PermissionLevel};
use pumpkin_plugin_api::{
    Context, EventHandler, Plugin, PluginMetadata, Server, permissions, register_plugin,
};
use tracing::info;

use session::{
    CHUNK_LOADS, CHUNK_SAVES, CHUNK_SENDS, CHUNKS_ON, LIVE, PACKETS_ON, PKT_IN, PKT_OUT,
    PKT_OUT_BYTES, PLAYERS_ON, SESSION, TICKS_ON,
};

pub static DATA_FOLDER: OnceLock<String> = OnceLock::new();
pub static LAST_TICK: AtomicI32 = AtomicI32::new(0);

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

struct TickWatcher;

impl EventHandler<ServerTickEndEvent> for TickWatcher {
    fn handle(&self, server: Server, event: ServerTickEndEventData) -> ServerTickEndEventData {
        let ms = event.duration_nanos as f32 / 1_000_000.0;
        LAST_TICK.store(event.tick, Ordering::Relaxed);

        if let Ok(mut live) = LIVE.lock() {
            live.push(ms);
        }
        monitor::report_slow_tick(&server, event.tick, ms);

        let recording = TICKS_ON.load(Ordering::Acquire)
            || PACKETS_ON.load(Ordering::Acquire)
            || CHUNKS_ON.load(Ordering::Acquire);
        if !recording {
            return event;
        }

        let Ok(mut slot) = SESSION.lock() else {
            return event;
        };
        let Some(session) = slot.as_mut() else {
            return event;
        };
        session.last_tick = event.tick;

        if TICKS_ON.load(Ordering::Relaxed) {
            session.durations_ms.push(ms);
            if ms > 50.0 {
                session.over_budget += 1;
            }
            if session.worst.last().is_none_or(|w| ms > w.1) {
                session.note_worst(event.tick, ms);
            }
            if let Some(csv) = session.ticks_csv.as_mut() {
                let _ = writeln!(csv, "{},{}", event.tick, event.duration_nanos);
            }
        }

        if PACKETS_ON.load(Ordering::Relaxed) {
            let pin = PKT_IN.swap(0, Ordering::Relaxed);
            let pout = PKT_OUT.swap(0, Ordering::Relaxed);
            let bytes = PKT_OUT_BYTES.swap(0, Ordering::Relaxed);
            session.pkt_in_total += pin;
            session.pkt_out_total += pout;
            session.pkt_out_bytes += bytes;
            if let Some(csv) = session.packets_csv.as_mut() {
                let _ = writeln!(csv, "{},{pin},{pout},{bytes}", event.tick);
            }
        }

        if CHUNKS_ON.load(Ordering::Relaxed) {
            let loads = CHUNK_LOADS.swap(0, Ordering::Relaxed);
            let saves = CHUNK_SAVES.swap(0, Ordering::Relaxed);
            let sends = CHUNK_SENDS.swap(0, Ordering::Relaxed);
            let t = &mut session.chunk_totals;
            t.0 += loads;
            t.1 += saves;
            t.2 += sends;
            if (loads, saves, sends) != (0, 0, 0)
                && let Some(csv) = session.chunks_csv.as_mut()
            {
                let _ = writeln!(csv, "{},{loads},{saves},{sends}", event.tick);
            }
        }

        event
    }
}

struct PacketIn;
impl EventHandler<PacketReceivedEvent> for PacketIn {
    fn handle(&self, _server: Server, event: PacketReceivedEventData) -> PacketReceivedEventData {
        if PACKETS_ON.load(Ordering::Relaxed) {
            PKT_IN.fetch_add(1, Ordering::Relaxed);
        }
        event
    }
}

struct PacketOut;
impl EventHandler<PacketSentEvent> for PacketOut {
    fn handle(&self, _server: Server, event: PacketSentEventData) -> PacketSentEventData {
        if PACKETS_ON.load(Ordering::Relaxed) {
            PKT_OUT.fetch_add(1, Ordering::Relaxed);
            PKT_OUT_BYTES.fetch_add(event.raw_payload.len() as u64, Ordering::Relaxed);
            // type name from the debug repr, good enough for a top-10 table
            let name = format!("{:?}", event.packet);
            let name = name
                .split(['(', ' ', '{'])
                .next()
                .unwrap_or("?")
                .to_string();
            if let Ok(mut slot) = SESSION.lock()
                && let Some(session) = slot.as_mut()
            {
                *session.pkt_types_out.entry(name).or_insert(0) += 1;
            }
        }
        event
    }
}

struct ChunkCounter;
impl EventHandler<ChunkLoadEvent> for ChunkCounter {
    fn handle(&self, _server: Server, event: ChunkLoadEventData) -> ChunkLoadEventData {
        if CHUNKS_ON.load(Ordering::Relaxed) {
            CHUNK_LOADS.fetch_add(1, Ordering::Relaxed);
        }
        event
    }
}
impl EventHandler<ChunkSaveEvent> for ChunkCounter {
    fn handle(&self, _server: Server, event: ChunkSaveEventData) -> ChunkSaveEventData {
        if CHUNKS_ON.load(Ordering::Relaxed) {
            CHUNK_SAVES.fetch_add(1, Ordering::Relaxed);
        }
        event
    }
}
impl EventHandler<ChunkSendEvent> for ChunkCounter {
    fn handle(&self, _server: Server, event: ChunkSendEventData) -> ChunkSendEventData {
        if CHUNKS_ON.load(Ordering::Relaxed) {
            CHUNK_SENDS.fetch_add(1, Ordering::Relaxed);
        }
        event
    }
}

struct PlayerLog;
impl EventHandler<PlayerJoinEvent> for PlayerLog {
    fn handle(&self, server: Server, event: PlayerJoinEventData) -> PlayerJoinEventData {
        bar::add_player(&server, &event.player.get_name());
        if PLAYERS_ON.load(Ordering::Relaxed)
            && let Ok(mut slot) = SESSION.lock()
            && let Some(session) = slot.as_mut()
        {
            session.joins += 1;
            if let Some(csv) = session.players_csv.as_mut() {
                let _ = writeln!(csv, "{},join,{}", unix_ms(), event.player.get_name());
            }
        }
        event
    }
}
impl EventHandler<PlayerLeaveEvent> for PlayerLog {
    fn handle(&self, _server: Server, event: PlayerLeaveEventData) -> PlayerLeaveEventData {
        bar::remove_player(&event.player.get_name());
        if PLAYERS_ON.load(Ordering::Relaxed)
            && let Ok(mut slot) = SESSION.lock()
            && let Some(session) = slot.as_mut()
        {
            session.leaves += 1;
            if let Some(csv) = session.players_csv.as_mut() {
                let _ = writeln!(csv, "{},leave,{}", unix_ms(), event.player.get_name());
            }
        }
        event
    }
}

pub fn spawn_entity_sampler() -> u32 {
    pumpkin_plugin_api::scheduler::schedule_repeating_task(100, 100, |server: Server| {
        let tick = LAST_TICK.load(Ordering::Relaxed);
        if let Ok(mut slot) = SESSION.lock()
            && let Some(session) = slot.as_mut()
            && let Some(csv) = session.entities_csv.as_mut()
        {
            for world in server.get_all_worlds() {
                let count = world.get_entities().len();
                let _ = writeln!(csv, "{tick},{},{count}", world.get_name());
            }
        }
    })
}

struct Pulse;

impl Plugin for Pulse {
    fn new() -> Self {
        Pulse
    }

    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "pulse".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            authors: vec!["MegalithOfficial".into()],
            description: "Performance monitoring and recording for Pumpkin servers.".into(),
            dependencies: vec![],
            permissions: vec![
                permissions::FS_WRITE_DATA.into(),
                permissions::SYS_INFO.into(),
            ],
        }
    }

    fn on_load(&mut self, context: Context) -> pumpkin_plugin_api::Result<()> {
        let _ = DATA_FOLDER.set(context.get_data_folder());

        context.register_event_handler::<ServerTickEndEvent, _>(
            TickWatcher,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<PacketReceivedEvent, _>(
            PacketIn,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<PacketSentEvent, _>(
            PacketOut,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<ChunkLoadEvent, _>(
            ChunkCounter,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<ChunkSaveEvent, _>(
            ChunkCounter,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<ChunkSendEvent, _>(
            ChunkCounter,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<PlayerJoinEvent, _>(
            PlayerLog,
            EventPriority::Normal,
            false,
        )?;
        context.register_event_handler::<PlayerLeaveEvent, _>(
            PlayerLog,
            EventPriority::Normal,
            false,
        )?;

        context
            .register_permission(&Permission {
                node: "pulse:command".into(),
                description: "Use the /pulse command".into(),
                default: PermissionDefault::Op(PermissionLevel::Two),
                children: vec![],
            })
            .map_err(|e| e.to_string())?;

        context.register_command(commands::build(), "pulse:command");

        info!("pulse 1.0.0 ready. /pulse for commands");
        Ok(())
    }

    fn on_unload(&mut self, _context: Context) -> pumpkin_plugin_api::Result<()> {
        bar::disable();
        if let Some(session) = SESSION.lock().unwrap_or_else(|e| e.into_inner()).take() {
            commands::cancel_session_tasks(&session, true);
            info!("pulse: {}", session.finish());
        }
        Ok(())
    }
}

register_plugin!(Pulse);
