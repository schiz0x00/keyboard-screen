//! Draw the Claude subscription usage limits onto the Aula F75 Max screen.

mod api;
mod canvas;
mod display;
mod font;
mod hid;
mod json;
mod probe;
mod render;
mod state;
mod usage;

use state::{Snapshot, Source};
use std::time::{Duration, Instant};

/// How often the watch loop wakes to check the cheap local signals.
const SLICE: Duration = Duration::from_secs(2);
/// Floor between two usage-triggered refreshes, so a busy session cannot turn
/// every keystroke's worth of tokens into its own ping.
const MIN_BURST_GAP: u64 = 15;

const USAGE: &str = "\
keyboard-screen - Claude usage limits on the Aula F75 Max 128x128 screen

USAGE:
    keyboard-screen [OPTIONS]

OPTIONS:
    -w, --watch [SECS]   Keep refreshing (default 60s, minimum 60s). Between
                         pings, a rise in Claude Code's usage file refreshes the
                         screen at once.
    -s, --slot N         Display slot to write, 1-255 (default 1)
    -n, --no-refresh     Do not ping the API; use cached / Claude Code data only
    -o, --preview FILE   Also write the frame as a PPM image for inspection
        --dry-run        Render but do not touch the keyboard
        --test-pattern   Push an unmistakable test frame instead of the dashboard
        --wireless       Push over the 2.4GHz dongle instead of USB (EXPERIMENTAL:
                         the wireless framing is inferred, not confirmed)
    -v, --verbose        Log what is happening
        --probe-wireless Investigate the 2.4GHz dongle (read-only) and exit
        --probe-write    Drive the RGB over 2.4GHz with documented opcodes, to test
                         whether the keyboard acts on wireless writes at all
    -h, --help           Show this help
    -V, --version        Show the version

Usage is read from the anthropic-ratelimit-unified-* headers of a ~9-token
Haiku ping, authenticated with the Claude Code OAuth token. It spends
subscription quota, never API credits.
";

struct Args {
    watch: Option<u64>,
    slot: u8,
    refresh: bool,
    preview: Option<String>,
    dry_run: bool,
    verbose: bool,
    wireless: bool,
    test_pattern: bool,
    variant: String,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        watch: None,
        slot: 1,
        refresh: true,
        preview: None,
        dry_run: false,
        verbose: false,
        wireless: false,
        test_pattern: false,
        variant: "a".to_string(),
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "-V" | "--version" => {
                println!("keyboard-screen {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "-w" | "--watch" => {
                // The interval is optional; only consume a following numeric arg.
                let secs = argv
                    .get(i + 1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .inspect(|_| i += 1)
                    .unwrap_or(60);
                // A ping costs quota; below a minute it is pure waste.
                a.watch = Some(secs.max(60));
            }
            "-s" | "--slot" => {
                i += 1;
                a.slot = argv
                    .get(i)
                    .ok_or("--slot needs a value")?
                    .parse()
                    .map_err(|_| "--slot must be 1-255")?;
            }
            "-n" | "--no-refresh" => a.refresh = false,
            "-o" | "--preview" => {
                i += 1;
                a.preview = Some(argv.get(i).ok_or("--preview needs a path")?.clone());
            }
            "--dry-run" => a.dry_run = true,
            "--wireless" => a.wireless = true,
            "--variant" => {
                i += 1;
                a.variant = argv.get(i).ok_or("--variant needs a letter")?.clone();
            }
            "--test-pattern" => a.test_pattern = true,
            "--probe-write" => {
                if let Err(e) = crate::probe::write_test() {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "--probe-wireless" => {
                if let Err(e) = crate::probe::run(10) {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "-v" | "--verbose" => a.verbose = true,
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    Ok(a)
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    match args.watch {
        None => {
            if let Err(e) = tick(&args, &mut None) {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        Some(interval) => watch(&args, interval),
    }
}

/// One refresh-render-upload cycle.
///
/// `last` holds the frame the screen is currently showing. Uploading a full
/// 128x128 frame is the expensive half of a tick, and most ticks land on
/// numbers that have not moved, so an identical frame is dropped rather than
/// pushed again. It is only updated once the upload has actually succeeded.
fn tick(args: &Args, last: &mut Option<Vec<u8>>) -> Result<(), String> {
    if args.test_pattern {
        let tag = if args.wireless { "2.4G" } else { "USB" };
        let canvas = render::test_pattern(tag);
        if args.dry_run {
            return args
                .preview
                .as_ref()
                .map_or(Ok(()), |p| write_ppm(p, &canvas));
        }
        let stream = display::encode(&canvas);
        if last.as_deref() == Some(stream.as_slice()) {
            if args.verbose {
                eprintln!("frame unchanged - skipping upload");
            }
            return Ok(());
        }
        return if args.wireless {
            display::upload_wireless(&stream, args.slot, wireless_variant(args)?, args.verbose)
                .inspect(|()| *last = Some(stream))
        } else {
            display::upload(&stream, args.slot, args.verbose).inspect(|()| *last = Some(stream))
        };
    }

    let snap = collect(args);
    if args.verbose {
        eprintln!(
            "source={} age={}s 5h={:?} week={:?}",
            snap.source.label(),
            snap.age,
            snap.session.map(|m| m.percent_used),
            snap.week.map(|m| m.percent_used),
        );
    }

    let canvas = render::dashboard(&snap);

    if let Some(path) = &args.preview {
        write_ppm(path, &canvas)?;
        if args.verbose {
            eprintln!("preview written to {path}");
        }
    }
    if args.dry_run {
        return Ok(());
    }
    let stream = display::encode(&canvas);
    if last.as_deref() == Some(stream.as_slice()) {
        if args.verbose {
            eprintln!("frame unchanged - skipping upload");
        }
        return Ok(());
    }
    if args.wireless {
        return display::upload_wireless(&stream, args.slot, wireless_variant(args)?, args.verbose)
            .inspect(|()| *last = Some(stream));
    }
    match display::upload(&stream, args.slot, args.verbose) {
        Ok(()) => {
            *last = Some(stream);
            Ok(())
        }
        // The screen is wired-only, so a keyboard on 2.4G or Bluetooth simply
        // has no endpoint to write to. That is the expected state half the
        // time, not a fault - keep the last frame and say so once.
        Err(e) if hid::find(hid::RAW_USAGE_PAGE).is_err() => {
            if args.verbose {
                eprintln!("keyboard is not on USB; screen keeps its last frame ({e})");
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Live ping first; fall back through our cache to Claude Code's own file, so
/// the screen degrades to "old numbers, labelled old" rather than to nothing.
fn collect(args: &Args) -> Snapshot {
    if args.refresh {
        match api::fetch() {
            Ok(live) if !live.is_empty() => {
                state::save_cache(&live);
                return Snapshot::from_live(&live);
            }
            Ok(_) => eprintln!("warning: ping returned no usage headers"),
            Err(e) => eprintln!("warning: live refresh failed: {e}"),
        }
    }
    state::load_cache()
        .or_else(state::load_claude_code)
        .unwrap_or(Snapshot {
            session: None,
            week: None,
            source: Source::Cache,
            age: 0,
        })
}

/// Refresh forever.
///
/// Three things make this steadier than a plain `sleep(interval)` loop:
/// a suspended laptop wakes to a wall clock that has jumped; a failed ping must
/// not wait a full interval before trying again; and usage that climbs mid-
/// interval should reach the screen at once rather than up to a minute late.
///
/// That last one cannot be done by pinging harder - every ping spends quota, so
/// the API stays on the interval. Instead we poll Claude Code's own
/// `usage-exact.json`, which is a free local read, every couple of seconds: when
/// it shows more usage than we last saw there, something has just been spent and
/// a refresh is worth its ping. Quiet stretches never trigger it, so the loop
/// settles straight back to the plain interval.
fn watch(args: &Args, interval: u64) {
    let mut wall = state::now();
    let mut failures: u32 = 0;
    // The frame currently on the screen; ticks that render the same one skip
    // the upload entirely.
    let mut last: Option<Vec<u8>> = None;
    // Highest reading seen in Claude Code's file, so each climb fires once.
    let mut seen = state::claude_code_peak();
    let mut last_burst = Instant::now() - Duration::from_secs(MIN_BURST_GAP);

    loop {
        let started = Instant::now();
        let ok = tick(args, &mut last)
            .map_err(|e| eprintln!("error: {e}"))
            .is_ok();
        failures = if ok { 0 } else { (failures + 1).min(6) };

        // Back off on repeated failure, but never past one interval * 8.
        let mut wait = if failures == 0 {
            interval
        } else {
            (interval * 2u64.pow(failures.min(3))).min(interval * 8)
        };
        wait = wait.saturating_sub(started.elapsed().as_secs());

        // Sleep in short slices so a resumed machine is noticed promptly: if the
        // wall clock jumped further than the monotonic clock, we were suspended
        // and the numbers on screen are older than they claim. The same slices
        // are where the cheap usage check happens.
        let deadline = Instant::now() + Duration::from_secs(wait);
        while Instant::now() < deadline {
            std::thread::sleep(SLICE.min(deadline - Instant::now()));
            let now = state::now();
            let drift = now - wall - SLICE.as_secs() as i64;
            wall = now;
            if drift > 30 {
                if args.verbose {
                    eprintln!("clock jumped {drift}s (resume?) - refreshing now");
                }
                break;
            }

            let Some(peak) = state::claude_code_peak() else {
                continue;
            };
            let climbed = seen.is_some_and(|s| peak > s + 0.05);
            seen = Some(seen.map_or(peak, |s| s.max(peak)));
            // Rate-limit the bursts: a busy session moves the number constantly,
            // and each burst is a ping plus a full screen upload.
            if climbed && last_burst.elapsed() >= Duration::from_secs(MIN_BURST_GAP) {
                last_burst = Instant::now();
                if args.verbose {
                    eprintln!("usage rose to {peak:.1}% - refreshing now");
                }
                break;
            }
        }
        wall = state::now();
    }
}

fn wireless_variant(args: &Args) -> Result<&'static display::WirelessVariant, String> {
    display::WIRELESS_VARIANTS
        .iter()
        .find(|(name, _)| *name == args.variant)
        .map(|(_, v)| v)
        .ok_or_else(|| {
            let names: Vec<&str> = display::WIRELESS_VARIANTS.iter().map(|(n, _)| *n).collect();
            format!("unknown --variant {}; try one of {:?}", args.variant, names)
        })
}

/// Binary PPM, for eyeballing the frame without a keyboard attached.
fn write_ppm(path: &str, c: &canvas::Canvas) -> Result<(), String> {
    let mut out = format!("P6\n{} {}\n255\n", canvas::W, canvas::H).into_bytes();
    for y in 0..canvas::H as i32 {
        for x in 0..canvas::W as i32 {
            let p = c.get(x, y);
            out.extend_from_slice(&[p.0, p.1, p.2]);
        }
    }
    std::fs::write(path, out).map_err(|e| format!("writing {path}: {e}"))
}
