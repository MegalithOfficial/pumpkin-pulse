use std::sync::Mutex;

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::text::TextComponent;
use tracing::warn;

#[derive(Clone)]
pub enum Recipient {
    Console,
    Player(String),
}

pub struct TickMonitor {
    pub threshold_ms: f32,
    pub recipient: Recipient,
}

pub static TICK_MONITOR: Mutex<Option<TickMonitor>> = Mutex::new(None);

pub fn report_slow_tick(server: &Server, tick: i32, duration_ms: f32) {
    let recipient = {
        let monitor = TICK_MONITOR
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let Some(monitor) = monitor.as_ref() else {
            return;
        };
        if duration_ms < monitor.threshold_ms {
            return;
        }
        monitor.recipient.clone()
    };

    let message = format!("pulse: tick {tick} took {duration_ms:.2}ms");
    match recipient {
        Recipient::Console => warn!("{message}"),
        Recipient::Player(name) => {
            if let Some(player) = server.get_player_by_name(&name) {
                player.send_system_message(TextComponent::text(&message), false);
            }
        }
    }
}
