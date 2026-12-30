mod allow;
mod app;
mod assets;
mod clock;
mod config;
mod connect;
mod demo;
mod diff;
mod dispatch;
mod events;
mod flags;
mod forge;
mod gate;
mod gitlab;
mod guards;
mod help;
mod hook;
mod issues;
mod keys;
mod metrics;
mod micro_studio;
mod notify;
mod phrases;
mod pipeline;
mod plain_lines;
mod plans;
mod policy;
mod prompt;
mod sanitize;
mod scene;
mod ship;
mod short_paths;
mod skills;
mod studio_renderer;
mod team;
mod tickets;
mod tui;
mod ui;
mod usage;
mod why;
mod worktrees;

use std::{
    error::Error,
    io::{self, Read},
    path::{Path, PathBuf},
    process,
    time::Instant,
};

use config::{ConfigError, StudioConfig};
use events::{
    AgentCommand, CliCommand, MetricsOptions, SetupCommand, ShowCommand, Which, append_wire_event,
    cli_usage, parse_cli_args, resolve_events_path,
};
use forge::Forge;

#[tokio::main]
async fn main() {
    if let Err(err) = run(std::env::args().collect()) {
        eprintln!("hakoniwa: {err}");
        process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<(), Box<dyn Error>> {
    let is_hook = args.get(1).is_some_and(|a| a == "hook");
    match parse_cli_args(args) {
        Ok(command) => run_command(command),
        // A hook must never fail the agent, even when its own flags are wrong.
        Err(e) if is_hook => {
            eprintln!("hakoniwa hook: {e}");
            println!("{{}}");
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn run_command(command: CliCommand) -> Result<(), Box<dyn Error>> {
    match command {
        CliCommand::Show(command) => show(command).map_err(Into::into),
        CliCommand::Setup(command) => set_up(command).map_err(Into::into),
        CliCommand::Agent(command) => run_for_agent(command).map_err(Into::into),
        CliCommand::RunTui {
            config_path,
            events_path,
            replay,
            demo,
        } => open_office(config_path.as_deref(), events_path, replay, demo),
    }
}

/// Prints what was done.
fn set_up(command: SetupCommand) -> Result<(), ConfigError> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let project = Path::new(".");
    let done = match command {
        SetupCommand::Connect(opts) => connect::run(&opts, project, home.as_deref()),
        SetupCommand::Skills(opts) => skills::run(&opts, project, home.as_deref()),
    };
    done.map(|report| print!("{report}"))
}

fn run_for_agent(command: AgentCommand) -> Result<(), ConfigError> {
    match command {
        AgentCommand::Emit {
            config_path,
            events_path,
            wire,
        } => resolve_events_path(events_path, config_path.as_deref())
            .and_then(|events_file| append_wire_event(&events_file, &wire)),
        AgentCommand::Run(opts) => dispatch::run_cli(&opts).map(|code| process::exit(code)),
        AgentCommand::Gate(opts) => gate::run(&opts).map(|outcome| {
            eprintln!("hakoniwa gate: {}", gate::describe(outcome));
            process::exit(gate::exit_code(outcome));
        }),
        AgentCommand::Hook(opts) => {
            println!("{}", answer_hook(opts));
            Ok(())
        }
    }
}

fn show(command: ShowCommand) -> Result<(), ConfigError> {
    match command {
        ShowCommand::Help => {
            print!("{}", cli_usage());
            Ok(())
        }
        ShowCommand::Metrics(opts) => show_metrics(opts),
    }
}

/// Prints the figures of one pipeline, or a list of them all.
fn show_metrics(opts: MetricsOptions) -> Result<(), ConfigError> {
    let cfg = StudioConfig::load_or_default(opts.config_path.as_deref())?;
    let recorded = metrics::Recorded::read(&cfg.events_file)?;
    for note in &recorded.skipped {
        eprintln!("hakoniwa metrics: {note}");
    }
    let shown = if opts.json {
        metrics_json(&recorded, opts.which)
    } else {
        metrics_text(&recorded, opts.which, cfg.forge)
    };
    shown.map(|shown| print!("{shown}"))
}

/// `forge` is the configured one; without it, the project's `origin` says.
fn metrics_text(
    recorded: &metrics::Recorded,
    which: Which,
    forge: Option<Forge>,
) -> Result<String, ConfigError> {
    Ok(match which {
        Which::One(id) => {
            let figures = recorded.figures(id)?;
            let request = forge.unwrap_or_else(origin_forge).request();
            metrics::report(&figures, request, local_time)
        }
        Which::All => metrics::list(&recorded.all()?, local_time),
    })
}

fn metrics_json(recorded: &metrics::Recorded, which: Which) -> Result<String, ConfigError> {
    let json = match which {
        Which::One(id) => metrics::json(&recorded.figures(id)?),
        Which::All => recorded.all()?.iter().map(metrics::json).collect(),
    };
    Ok(format!("{json}\n"))
}

/// The forge of this project's `origin`. The figures are worth showing without it too.
fn origin_forge() -> Forge {
    Forge::of_project(Path::new("git"), Path::new(".")).unwrap_or_else(|e| {
        eprintln!(
            "hakoniwa metrics: couldn't read origin's URL, so taking the project to be on \
             GitHub: {e}"
        );
        Forge::default()
    })
}

/// `unix_ms` as local date and time.
fn local_time(unix_ms: u64) -> String {
    clock::DateTime::local(unix_ms / 1000).to_string()
}

/// Never fails the agent: reads what it can, and always answers with valid JSON.
fn answer_hook(mut opts: hook::HookOptions) -> String {
    opts.env_agent = std::env::var("HAKONIWA_AGENT_ID").ok();
    opts.env_run = std::env::var_os(dispatch::RUN_ENV).is_some_and(|v| !v.is_empty());
    opts.state_dir = allow::state_dir(|name| std::env::var_os(name));
    let mut payload = String::new();
    let _ = io::stdin().read_to_string(&mut payload);
    hook::run_hook(&payload, &opts)
}

fn open_office(
    config_path: Option<&Path>,
    events_path: Option<PathBuf>,
    replay: bool,
    demo: bool,
) -> Result<(), Box<dyn Error>> {
    tui::run(if demo {
        demo_options()
    } else {
        office_options(config_path, events_path, replay)?
    })
}

/// The demo plays the built-in team whatever this folder holds.
fn demo_options() -> tui::Options {
    tui::Options {
        cfg: StudioConfig {
            title: "HAKONIWA · DEMO".to_string(),
            ..StudioConfig::default()
        },
        rules: None,
        replay: false,
        demo: Some(demo::Demo::new(Instant::now())),
    }
}

/// Validates the config before the terminal is touched, so startup errors print cleanly.
fn office_options(
    config_path: Option<&Path>,
    events_path: Option<PathBuf>,
    replay: bool,
) -> Result<tui::Options, ConfigError> {
    let mut cfg = StudioConfig::load_or_default(config_path)?;
    cfg.events_file = events_path.unwrap_or(cfg.events_file);
    Ok(tui::Options {
        cfg,
        rules: allow::AllowFile::from_env(config_path),
        replay,
        demo: None,
    })
}
