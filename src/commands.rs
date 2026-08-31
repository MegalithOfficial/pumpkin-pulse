use std::sync::atomic::Ordering;

use pumpkin_plugin_api::Server;
use pumpkin_plugin_api::command::{
    Arg, ArgumentType, Command, CommandError, CommandNode, CommandSender, ConsumedArgs, StringType,
};
use pumpkin_plugin_api::commands::CommandHandler;
use pumpkin_plugin_api::text::TextComponent;
use tracing::info;

use crate::DATA_FOLDER;
use crate::bar::{self, Metric};
use crate::monitor::{Recipient, TICK_MONITOR, TickMonitor};
use crate::session::{Channel, LIVE, SESSION, Session, TickStats};

fn reply(sender: &CommandSender, message: impl Into<String>) {
    let message = message.into();
    sender.send_message(TextComponent::text(&message));
}

fn default_channels() -> Vec<Channel> {
    vec![
        Channel::Ticks,
        Channel::Chunks,
        Channel::Players,
        Channel::Entities,
    ]
}

fn parse_start_options(args: &ConsumedArgs) -> Result<(Vec<Channel>, Option<u64>), String> {
    let Arg::Simple(raw) = args.get_value("options") else {
        return Ok((default_channels(), None));
    };

    let mut channels = Vec::new();
    let mut timeout = None;
    let mut parts = raw.split_whitespace();

    while let Some(part) = parts.next() {
        if part == "--timeout" {
            let value = parts
                .next()
                .ok_or_else(|| "--timeout needs a number of seconds".to_string())?;
            timeout = Some(parse_timeout(value)?);
            continue;
        }
        if let Some(value) = part.strip_prefix("--timeout=") {
            timeout = Some(parse_timeout(value)?);
            continue;
        }
        if part.starts_with("--") {
            return Err(format!("unknown option '{part}'"));
        }

        for name in part.split(',').filter(|name| !name.is_empty()) {
            if name == "all" {
                channels = Channel::ALL.to_vec();
                continue;
            }
            let channel = Channel::parse(name).ok_or_else(|| {
                format!(
                    "unknown channel '{name}'. options: ticks, packets, chunks, players, entities, all"
                )
            })?;
            if !channels.contains(&channel) {
                channels.push(channel);
            }
        }
    }

    if channels.is_empty() {
        channels = default_channels();
    }
    Ok((channels, timeout))
}

fn parse_timeout(value: &str) -> Result<u64, String> {
    let seconds = value
        .parse::<u64>()
        .map_err(|_| "timeout must be a number of seconds".to_string())?;
    if !(1..=86_400).contains(&seconds) {
        return Err("timeout must be between 1 and 86400 seconds".into());
    }
    Ok(seconds)
}

pub(crate) fn cancel_session_tasks(session: &Session, include_timeout: bool) {
    if let Some(task) = session.entity_task {
        pumpkin_plugin_api::scheduler::cancel_task(task);
    }
    if include_timeout && let Some(task) = session.timeout_task {
        pumpkin_plugin_api::scheduler::cancel_task(task);
    }
}

fn finish_after_timeout() {
    let session = SESSION
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(session) = session {
        cancel_session_tasks(&session, false);
        info!("pulse: timed {}", session.finish());
    }
}

pub struct StartCmd;

impl CommandHandler for StartCmd {
    fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let (channels, timeout) = match parse_start_options(&args) {
            Ok(options) => options,
            Err(error) => {
                reply(&sender, error);
                return Ok(0);
            }
        };

        let mut slot = SESSION.lock().unwrap_or_else(|error| error.into_inner());
        if slot.is_some() {
            reply(&sender, "a session is already running, /pulse stop first");
            return Ok(0);
        }

        let folder = DATA_FOLDER.get().cloned().unwrap_or_else(|| "data".into());
        match Session::begin(&folder, channels, current_tick(&server), timeout) {
            Ok(mut session) => {
                if session.channels.contains(&Channel::Entities) {
                    session.entity_task = Some(crate::spawn_entity_sampler());
                }
                if let Some(seconds) = timeout {
                    session.timeout_task =
                        Some(pumpkin_plugin_api::scheduler::schedule_delayed_task(
                            seconds.saturating_mul(20),
                            |_| finish_after_timeout(),
                        ));
                }

                let names: Vec<_> = session
                    .channels
                    .iter()
                    .map(|channel| channel.name())
                    .collect();
                let timeout_text = timeout
                    .map(|seconds| format!(" for {seconds}s"))
                    .unwrap_or_default();
                info!("pulse: session started ({})", names.join(","));
                reply(
                    &sender,
                    format!(
                        "recording {}{timeout_text} -> {}",
                        names.join(","),
                        session.dir
                    ),
                );
                *slot = Some(session);
            }
            Err(error) => reply(&sender, format!("couldn't start: {error}")),
        }
        Ok(1)
    }
}

pub struct StopCmd;

impl CommandHandler for StopCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let session = SESSION
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        match session {
            Some(session) => {
                cancel_session_tasks(&session, true);
                let digest = session.finish();
                info!("pulse: {digest}");
                reply(&sender, digest);
            }
            None => reply(&sender, "nothing is recording"),
        }
        Ok(1)
    }
}

pub struct StatusCmd;

impl CommandHandler for StatusCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let slot = SESSION.lock().unwrap_or_else(|error| error.into_inner());
        match slot.as_ref() {
            Some(session) => {
                let names: Vec<_> = session
                    .channels
                    .iter()
                    .map(|channel| channel.name())
                    .collect();
                let timeout = session
                    .timeout_seconds
                    .map(|seconds| format!(", timeout {seconds}s"))
                    .unwrap_or_default();
                reply(
                    &sender,
                    format!(
                        "recording {} for {:.0}s{timeout} -> {}",
                        names.join(","),
                        session.elapsed_seconds(),
                        session.dir
                    ),
                );
            }
            None => reply(&sender, "idle. /pulse start [channels] to record"),
        }
        Ok(1)
    }
}

fn short_stats(label: &str, stats: &TickStats) -> String {
    format!(
        "{label}: mean {:.2}ms, p95 {:.2}ms, max {:.2}ms",
        stats.mean, stats.p95, stats.max
    )
}

pub struct TpsCmd;

impl CommandHandler for TpsCmd {
    fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let live = LIVE.lock().unwrap_or_else(|error| error.into_inner());
        let Some(ten_seconds) = live.stats_for(200) else {
            reply(&sender, "no ticks seen yet");
            return Ok(0);
        };

        let mut lines = vec![format!(
            "TPS {:.2} | server MSPT {:.2}",
            server.get_tps().min(20.0),
            server.get_mspt()
        )];
        lines.push(short_stats("10s", &ten_seconds));
        if let Some(one_minute) = live.stats_for(1200)
            && one_minute.count > ten_seconds.count
        {
            lines.push(short_stats("1m", &one_minute));
        }
        if let Some(five_minutes) = live.stats_for(6000)
            && five_minutes.count > 1200
        {
            lines.push(short_stats("5m", &five_minutes));
        }
        reply(&sender, lines.join("\n"));
        Ok(1)
    }
}

fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

fn ping_summary(mut pings: Vec<u32>) -> Option<String> {
    if pings.is_empty() {
        return None;
    }
    pings.sort_unstable();
    let mean = pings.iter().map(|ping| *ping as u64).sum::<u64>() as f64 / pings.len() as f64;
    Some(format!(
        "ping {:.0}ms avg, {}ms median, {}ms min, {}ms max",
        mean,
        pings[pings.len() / 2],
        pings[0],
        pings[pings.len() - 1]
    ))
}

pub struct HealthCmd;

impl CommandHandler for HealthCmd {
    fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let players = server.get_all_players();
        let pings = players.iter().map(|player| player.get_ping()).collect();
        let worlds = server.get_all_worlds();
        let entity_count: usize = worlds.iter().map(|world| world.get_entities().len()).sum();
        let system = server.get_sys_info();

        let mut lines = vec![
            format!(
                "TPS {:.2} | MSPT {:.2}",
                server.get_tps().min(20.0),
                server.get_mspt()
            ),
            format!(
                "players {}/{} | worlds {} | entities {}",
                players.len(),
                server.get_max_players(),
                worlds.len(),
                entity_count
            ),
        ];
        if let Some(summary) = ping_summary(pings) {
            lines.push(summary);
        }
        if let (Some(used), Some(total)) = (system.used_memory, system.total_memory) {
            lines.push(format!(
                "host RAM {} / {}",
                format_bytes(used),
                format_bytes(total)
            ));
        }

        let mut host = Vec::new();
        if let Some(cpu_count) = system.cpu_count {
            host.push(format!("{cpu_count} CPUs"));
        }
        if let Some(os_name) = system.os_name {
            host.push(match system.os_version {
                Some(version) => format!("{os_name} {version}"),
                None => os_name,
            });
        }
        if !host.is_empty() {
            lines.push(host.join(" | "));
        }
        lines.push(format!("Pumpkin {}", system.pumpkin_version));

        reply(&sender, lines.join("\n"));
        Ok(1)
    }
}

pub struct PingCmd;

impl CommandHandler for PingCmd {
    fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        if let Arg::Simple(name) = args.get_value("player") {
            match server.get_player_by_name(name.trim()) {
                Some(player) => reply(
                    &sender,
                    format!("{}: {}ms", player.get_name(), player.get_ping()),
                ),
                None => reply(&sender, format!("player '{}' is not online", name.trim())),
            }
            return Ok(1);
        }

        let players = server.get_all_players();
        let pings = players.iter().map(|player| player.get_ping()).collect();
        match ping_summary(pings) {
            Some(summary) => reply(&sender, format!("{} players | {summary}", players.len())),
            None => reply(&sender, "no players are online"),
        }
        Ok(1)
    }
}

fn recipient(sender: &CommandSender) -> Recipient {
    sender
        .as_player()
        .map(|player| Recipient::Player(player.get_name()))
        .unwrap_or(Recipient::Console)
}

pub struct TickMonitorCmd;

impl CommandHandler for TickMonitorCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let value = match args.get_value("threshold") {
            Arg::Simple(value) => Some(value.trim().to_string()),
            _ => None,
        };
        let value = value.as_deref();
        let mut monitor = TICK_MONITOR
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        if value == Some("off") || value.is_none() && monitor.is_some() {
            *monitor = None;
            reply(&sender, "tick monitor stopped");
            return Ok(1);
        }

        let threshold = match value {
            Some(value) => match value.parse::<f32>() {
                Ok(value) if value.is_finite() && value >= 1.0 => value,
                _ => {
                    reply(&sender, "threshold must be at least 1ms, or use 'off'");
                    return Ok(0);
                }
            },
            None => 50.0,
        };
        *monitor = Some(TickMonitor {
            threshold_ms: threshold,
            recipient: recipient(&sender),
        });
        reply(&sender, format!("tick monitor started at {threshold:.1}ms"));
        Ok(1)
    }
}

pub struct HelpCmd;

pub struct BarEnableCmd;

impl CommandHandler for BarEnableCmd {
    fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        let Arg::Simple(value) = args.get_value("metrics") else {
            reply(&sender, "usage: /pulse bar enable tps,mspt,ping,ram");
            return Ok(0);
        };
        let metrics = match Metric::parse_list(&value) {
            Ok(metrics) => metrics,
            Err(error) => {
                reply(&sender, error);
                return Ok(0);
            }
        };
        let names = metrics
            .iter()
            .map(|metric| metric.name())
            .collect::<Vec<_>>()
            .join(",");
        bar::enable(&server, metrics);
        reply(&sender, format!("performance bar enabled: {names}"));
        Ok(1)
    }
}

pub struct BarDisableCmd;

impl CommandHandler for BarDisableCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        if bar::disable() {
            reply(&sender, "performance bar disabled");
        } else {
            reply(&sender, "performance bar is already disabled");
        }
        Ok(1)
    }
}

pub struct BarStatusCmd;

impl CommandHandler for BarStatusCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        match bar::status() {
            Some(metrics) => reply(&sender, format!("performance bar enabled: {metrics}")),
            None => reply(&sender, "performance bar is disabled"),
        }
        Ok(1)
    }
}

impl CommandHandler for HelpCmd {
    fn handle(
        &self,
        sender: CommandSender,
        _server: Server,
        _args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        reply(
            &sender,
            "pulse 1.0.0\n/pulse health | tps | ping [player]\n/pulse start [channels] [--timeout seconds]\n/pulse stop | status\n/pulse tickmonitor [milliseconds|off]\n/pulse bar enable <tps,mspt,ping,ram> | disable",
        );
        Ok(1)
    }
}

pub fn current_tick(_server: &Server) -> i32 {
    crate::LAST_TICK.load(Ordering::Relaxed)
}

pub fn build() -> Command {
    let options = CommandNode::argument("options", &ArgumentType::String(StringType::Greedy))
        .execute(StartCmd);
    let start = CommandNode::literal("start")
        .then(options)
        .execute(StartCmd);
    let player = CommandNode::argument("player", &ArgumentType::String(StringType::SingleWord))
        .execute(PingCmd);
    let ping = CommandNode::literal("ping").then(player).execute(PingCmd);
    let threshold =
        CommandNode::argument("threshold", &ArgumentType::String(StringType::SingleWord))
            .execute(TickMonitorCmd);
    let tick_monitor = CommandNode::literal("tickmonitor")
        .then(threshold)
        .execute(TickMonitorCmd);
    let metrics = CommandNode::argument("metrics", &ArgumentType::String(StringType::Greedy))
        .execute(BarEnableCmd);
    let bar_enable = CommandNode::literal("enable")
        .then(metrics)
        .execute(BarEnableCmd);
    let bar = CommandNode::literal("bar")
        .then(bar_enable)
        .then(CommandNode::literal("disable").execute(BarDisableCmd))
        .execute(BarStatusCmd);

    Command::new(
        &["pulse".to_string()],
        "Record and inspect Pumpkin server performance.",
    )
    .then(start)
    .then(CommandNode::literal("stop").execute(StopCmd))
    .then(CommandNode::literal("status").execute(StatusCmd))
    .then(CommandNode::literal("tps").execute(TpsCmd))
    .then(CommandNode::literal("health").execute(HealthCmd))
    .then(ping)
    .then(tick_monitor)
    .then(bar)
    .execute(HelpCmd)
}
