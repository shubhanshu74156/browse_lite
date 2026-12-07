//! Replays a browsing script against the core, acting as a fake platform.
//!
//! Usage: lite-browser-sim [--mobile|--desktop] [--max-live N] [--max-suspended N]
//!                         [--budget-mb N] <script.txt>
//!
//! Script lines (tab numbers are the ids printed by `open`):
//!   open <url> | open-bg <url> | activate <n> | close <n> | pin <n> | unpin <n>
//!   media <n> on|off | form <n> on|off | report <n> <MB>
//!   pressure moderate|critical | background | foreground | tick <secs> | stats
//!   # comment

use std::process::ExitCode;
use std::{env, fs};

use lite_browser_core::{
    BrowserCore, EngineCommand, Event, MemoryPolicy, MemoryPressureLevel, TabId,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut policy = MemoryPolicy::mobile();
    let mut script = None;
    let mut args = env::args().skip(1);
    while let Some(a) = args.next() {
        let mut num = |name: &str| -> Result<u64, String> {
            args.next()
                .and_then(|v| v.parse().ok())
                .ok_or(format!("{name} needs a number"))
        };
        match a.as_str() {
            "--mobile" => policy = MemoryPolicy::mobile(),
            "--desktop" => policy = MemoryPolicy::desktop(),
            "--max-live" => policy.max_live = num("--max-live")? as u32,
            "--max-suspended" => policy.max_suspended = num("--max-suspended")? as u32,
            "--budget-mb" => policy.memory_budget_kb = Some(num("--budget-mb")? * 1024),
            _ if a.starts_with("--") => return Err(format!("unknown flag {a}")),
            _ => script = Some(a),
        }
    }
    let path = script.ok_or("usage: lite-browser-sim [flags] <script.txt>")?;
    let text = fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;

    println!("policy: {policy:?}\n");
    let mut sim = Sim {
        core: BrowserCore::new(policy),
        now: 1_000_000,
        peak_live: 0,
        peak_views: 0,
    };
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        sim.line(line)
            .map_err(|e| format!("{path}:{}: {e}", lineno + 1))?;
    }
    let s = sim.core.stats();
    println!(
        "\nsummary: {} tabs, peak live views {}, peak views (live+suspended) {}",
        s.total, sim.peak_live, sim.peak_views
    );
    Ok(())
}

struct Sim {
    core: BrowserCore,
    now: i64,
    peak_live: usize,
    peak_views: usize,
}

impl Sim {
    fn line(&mut self, line: &str) -> Result<(), String> {
        let parts: Vec<&str> = line.split_whitespace().collect();
        let arg = |i: usize| {
            parts
                .get(i)
                .copied()
                .ok_or(format!("`{}` needs more arguments", parts[0]))
        };
        let tab = |i: usize| -> Result<TabId, String> {
            arg(i)?
                .parse()
                .map(TabId)
                .map_err(|_| format!("bad tab number `{}`", parts[i]))
        };
        let on = |i: usize| -> Result<bool, String> {
            match arg(i)? {
                "on" => Ok(true),
                "off" => Ok(false),
                o => Err(format!("expected on/off, got `{o}`")),
            }
        };

        self.now += 1;
        let ev = match parts[0] {
            "open" | "open-bg" => Event::OpenTab {
                url: arg(1)?.into(),
                space: None,
                background: parts[0] == "open-bg",
            },
            "activate" => Event::ActivateTab { id: tab(1)? },
            "close" => Event::CloseTab { id: tab(1)? },
            "pin" | "unpin" => Event::PinTab {
                id: tab(1)?,
                pinned: parts[0] == "pin",
            },
            "media" => Event::MediaStateChanged {
                id: tab(1)?,
                playing: on(2)?,
            },
            "form" => Event::FormDirty {
                id: tab(1)?,
                dirty: on(2)?,
            },
            "report" => {
                let mb: u64 = arg(2)?.parse().map_err(|_| "bad MB".to_string())?;
                Event::MemoryReport {
                    id: tab(1)?,
                    kb: mb * 1024,
                }
            }
            "pressure" => Event::MemoryPressure {
                level: match arg(1)? {
                    "moderate" => MemoryPressureLevel::Moderate,
                    "critical" => MemoryPressureLevel::Critical,
                    l => return Err(format!("unknown pressure `{l}`")),
                },
            },
            "background" => Event::AppBackgrounded,
            "foreground" => Event::AppForegrounded,
            "tick" => {
                self.now += arg(1)?
                    .parse::<i64>()
                    .map_err(|_| "bad seconds".to_string())?;
                Event::Tick
            }
            "stats" => {
                self.print_tabs();
                return Ok(());
            }
            other => return Err(format!("unknown command `{other}`")),
        };

        println!("> {line}");
        let out = self
            .core
            .handle_at(ev, self.now)
            .map_err(|e| e.to_string())?;
        if let Some(id) = out.opened_tab {
            println!("    (opened {id})");
        }
        self.execute(out.commands)?;
        self.core
            .check_invariants()
            .map_err(|e| format!("INVARIANT VIOLATED: {e}"))?;

        let s = self.core.stats();
        self.peak_live = self.peak_live.max(s.live);
        self.peak_views = self.peak_views.max(s.live + s.suspended);
        println!(
            "    = live {} | suspended {} | discarded {} | reported {} MB",
            s.live,
            s.suspended,
            s.discarded,
            s.reported_kb / 1024
        );
        Ok(())
    }

    /// Prints the commands and plays the platform's part: replies to state captures.
    fn execute(&mut self, cmds: Vec<EngineCommand>) -> Result<(), String> {
        for c in cmds {
            println!("    {}", describe(&c));
            if let EngineCommand::DestroyView {
                id,
                capture_state: true,
                capture_snapshot,
            } = c
            {
                let ev = Event::ViewDestroyed {
                    id,
                    saved_state: Some(format!("state-of-{}", id.0).into_bytes()),
                    snapshot_path: capture_snapshot.then(|| format!("snapshots/{}.png", id.0)),
                };
                let out = self
                    .core
                    .handle_at(ev, self.now)
                    .map_err(|e| e.to_string())?;
                self.execute(out.commands)?;
            }
        }
        Ok(())
    }

    fn print_tabs(&self) {
        println!("> stats");
        for t in self.core.tabs() {
            let marker = if Some(t.id) == self.core.active_tab() {
                "*"
            } else {
                " "
            };
            let mut flags = Vec::new();
            if t.pinned {
                flags.push("pinned");
            }
            if t.flags.playing_media {
                flags.push("media");
            }
            if t.flags.form_dirty {
                flags.push("form");
            }
            if t.saved_state.is_some() {
                flags.push("has-state");
            }
            println!(
                "   {marker} {:>3} {:<9} {:<28} {}",
                t.id.0,
                format!("{:?}", t.state),
                t.url,
                flags.join(",")
            );
        }
    }
}

fn describe(c: &EngineCommand) -> String {
    match c {
        EngineCommand::CreateView {
            id,
            url,
            restore_state,
        } => match restore_state {
            Some(s) => format!("CreateView {id} restore({} bytes) {url}", s.len()),
            None => format!("CreateView {id} load {url}"),
        },
        EngineCommand::DestroyView {
            id, capture_state, ..
        } => {
            format!(
                "DestroyView {id}{}",
                if *capture_state {
                    " (capture state)"
                } else {
                    ""
                }
            )
        }
        other => format!("{other:?}"),
    }
}
