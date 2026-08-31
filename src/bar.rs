use std::sync::Mutex;

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::boss_bar::{BossBar, BossBarColor, BossBarDivision};
use pumpkin_plugin_api::text::TextComponent;

#[derive(Clone, Copy, PartialEq)]
pub enum Metric {
    Tps,
    Mspt,
    Ping,
    Ram,
}

impl Metric {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tps => "tps",
            Self::Mspt => "mspt",
            Self::Ping => "ping",
            Self::Ram => "ram",
        }
    }

    pub fn parse_list(value: &str) -> Result<Vec<Self>, String> {
        let mut metrics = Vec::new();
        for name in value
            .split([',', '/'])
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            let metric = match name {
                "tps" => Self::Tps,
                "mspt" => Self::Mspt,
                "ping" => Self::Ping,
                "ram" => Self::Ram,
                "cpu" => {
                    return Err(
                        "Pumpkin's plugin API does not expose CPU usage yet. available metrics: tps, mspt, ping, ram"
                            .into(),
                    );
                }
                _ => {
                    return Err(format!(
                        "unknown bar metric '{name}'. options: tps, mspt, ping, ram"
                    ));
                }
            };
            if !metrics.contains(&metric) {
                metrics.push(metric);
            }
        }
        if metrics.is_empty() {
            return Err("choose at least one metric: tps, mspt, ping, ram".into());
        }
        Ok(metrics)
    }
}

struct MetricBar {
    metric: Metric,
    bar: BossBar,
}

struct BarState {
    bars: Vec<MetricBar>,
    task: u32,
    updates: u32,
    ram: Option<(u64, u64)>,
}

static BAR_STATE: Mutex<Option<BarState>> = Mutex::new(None);

fn color_for_ratio(ratio: f32, higher_is_better: bool) -> BossBarColor {
    let healthy = if higher_is_better { ratio } else { 1.0 - ratio };
    if healthy >= 0.7 {
        BossBarColor::Green
    } else if healthy >= 0.4 {
        BossBarColor::Yellow
    } else {
        BossBarColor::Red
    }
}

fn average_ping(server: &Server) -> Option<f32> {
    let players = server.get_all_players();
    if players.is_empty() {
        return None;
    }
    Some(
        players
            .iter()
            .map(|player| player.get_ping() as u64)
            .sum::<u64>() as f32
            / players.len() as f32,
    )
}

fn refresh(server: &Server) {
    let mut state = BAR_STATE.lock().unwrap_or_else(|error| error.into_inner());
    let Some(state) = state.as_mut() else {
        return;
    };

    if state.bars.iter().any(|bar| bar.metric == Metric::Ram)
        && (state.ram.is_none() || state.updates.is_multiple_of(10))
    {
        let system = server.get_sys_info();
        state.ram = system.used_memory.zip(system.total_memory);
    }
    state.updates = state.updates.wrapping_add(1);

    let tps = server.get_tps().min(20.0) as f32;
    let mspt = server.get_mspt() as f32;
    let ping = state
        .bars
        .iter()
        .any(|bar| bar.metric == Metric::Ping)
        .then(|| average_ping(server))
        .flatten();

    for metric_bar in &state.bars {
        let (title, ratio, higher_is_better) = match metric_bar.metric {
            Metric::Tps => (format!("TPS {tps:.2}"), (tps / 20.0).clamp(0.0, 1.0), true),
            Metric::Mspt => (
                format!("MSPT {mspt:.2}"),
                (mspt / 50.0).clamp(0.0, 1.0),
                false,
            ),
            Metric::Ping => {
                let value = ping.unwrap_or(0.0);
                (
                    format!("Ping {value:.0}ms"),
                    (value / 300.0).clamp(0.0, 1.0),
                    false,
                )
            }
            Metric::Ram => match state.ram {
                Some((used, total)) if total > 0 => {
                    let ratio = used as f32 / total as f32;
                    (
                        format!(
                            "Host RAM {:.1}/{:.1} GiB ({:.0}%)",
                            used as f64 / 1_073_741_824.0,
                            total as f64 / 1_073_741_824.0,
                            ratio * 100.0
                        ),
                        ratio.clamp(0.0, 1.0),
                        false,
                    )
                }
                _ => ("Host RAM unavailable".into(), 0.0, false),
            },
        };

        metric_bar.bar.set_title(TextComponent::text(&title));
        metric_bar.bar.set_health(ratio);
        metric_bar
            .bar
            .set_color(color_for_ratio(ratio, higher_is_better));
    }
}

pub fn enable(server: &Server, metrics: Vec<Metric>) {
    disable();

    let bars = metrics
        .into_iter()
        .map(|metric| MetricBar {
            metric,
            bar: BossBar::new(
                TextComponent::text("pulse"),
                BossBarColor::Green,
                BossBarDivision::NoDivision,
            ),
        })
        .collect::<Vec<_>>();

    for metric_bar in &bars {
        for player in server.get_all_players() {
            metric_bar.bar.add_player(player);
        }
    }

    let task = pumpkin_plugin_api::scheduler::schedule_repeating_task(20, 20, |server| {
        refresh(&server);
    });
    *BAR_STATE.lock().unwrap_or_else(|error| error.into_inner()) = Some(BarState {
        bars,
        task,
        updates: 0,
        ram: None,
    });
    refresh(server);
}

pub fn disable() -> bool {
    let state = BAR_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    let Some(state) = state else {
        return false;
    };
    pumpkin_plugin_api::scheduler::cancel_task(state.task);
    for metric_bar in state.bars {
        metric_bar.bar.remove_all();
    }
    true
}

pub fn status() -> Option<String> {
    BAR_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .map(|state| {
            state
                .bars
                .iter()
                .map(|bar| bar.metric.name())
                .collect::<Vec<_>>()
                .join(",")
        })
}

pub fn add_player(server: &Server, player_name: &str) {
    if let Some(state) = BAR_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        for metric_bar in &state.bars {
            if let Some(player) = server.get_player_by_name(player_name) {
                metric_bar.bar.add_player(player);
            }
        }
    }
}

pub fn remove_player(player_name: &str) {
    if let Some(state) = BAR_STATE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
    {
        for metric_bar in &state.bars {
            if let Some(player) = metric_bar
                .bar
                .get_players()
                .into_iter()
                .find(|player| player.get_name() == player_name)
            {
                metric_bar.bar.remove_player(player);
            }
        }
    }
}
