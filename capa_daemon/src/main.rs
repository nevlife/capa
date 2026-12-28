//! capad [--spec FILE] [--interval SEC] [--once]
//!
//! Between passes it reads process events; a pass walks /proc when one may change a matched
//! stage, once every RESCAN, or every pass without the events; a changed record brings one too.
//!
//! SIGHUP rereads the file, keeping the old one if the new breaks a rule. SIGTERM and SIGINT put
//! back what it set and exit; --once runs one pass and leaves it. Both first take over a crash's.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use capad::procevents::ProcEvents;
use capad::reconcile::Reconciler;
use capad::records::{self, RecordEvents, Woke};
use capad::signals::{Signal, Signals};

/// How long a pass may go without walking /proc, for what the events cannot say: a matched thread
/// that came and went while the socket was being read, or a kernel that stopped sending.
const RESCAN: Duration = Duration::from_secs(30);
const LONGEST: f64 = 9.2e18; // seconds: past this a wait's signed count of them overflows

fn print(lines: Vec<String>) {
    for l in lines {
        eprintln!("capad: {l}");
    }
}

fn usage() -> ExitCode {
    eprintln!("usage: capad [--spec FILE] [--interval SEC] [--once]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut path = None;
    let mut interval = 1.0_f64;
    let mut once = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--spec" => match args.next() {
                Some(p) => path = Some(p),
                None => return usage(),
            },
            "--interval" => match args.next().and_then(|s| s.parse::<f64>().ok()) {
                Some(s) if s > 0.0 && s < LONGEST => interval = s,
                _ => return usage(),
            },
            "--once" => once = true,
            _ => return usage(),
        }
    }
    let path = path.or_else(|| std::env::var("CAPA_SPEC").ok());
    let Some(path) = path.filter(|p| !p.is_empty()) else {
        eprintln!("capad: no chain file: pass --spec, or set CAPA_SPEC");
        return ExitCode::from(2);
    };

    let mut rec = match Reconciler::load(&path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("capad: {e}");
            return ExitCode::from(1);
        }
    };
    if once {
        print(rec.recover());
        print(rec.pass());
        return ExitCode::SUCCESS;
    }
    watch(rec, &path, interval)
}

fn watch(mut rec: Reconciler, path: &str, interval: f64) -> ExitCode {
    // Blocked before recover, so a reload sent at start waits instead of killing the daemon.
    let signals = match Signals::block() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("capad: signals: {e}");
            return ExitCode::from(1);
        }
    };
    print(rec.recover());
    eprintln!("capad: watching {path} every {interval}s");
    let mut events = match ProcEvents::open() {
        Ok(e) => Some(e),
        Err(e) => {
            eprintln!("capad: no process events ({e}), walking /proc every pass");
            None
        }
    };
    let mut changes = match RecordEvents::open(&capad::capa::record_dir()) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("capad: no record events ({e}), {}", records::LOST);
            None
        }
    };
    let interval = Duration::from_secs_f64(interval);
    let mut walk = true;
    let mut walked = Instant::now();
    let mut began = Instant::now();
    loop {
        if let Some(socket) = &events {
            match socket.drain(|event| rec.matters(event)) {
                Ok(needed) => walk |= needed,
                Err(e) => {
                    eprintln!("capad: process events lost ({e}), walking /proc every pass");
                    events = None;
                }
            }
        }
        // The pass reads every record, so what the events said until here is in it.
        if let Some(Err(e)) = changes.as_ref().map(RecordEvents::drain) {
            eprintln!("capad: record events lost ({e}), {}", records::LOST);
            changes = None;
        }
        if walk || events.is_none() || walked.elapsed() >= RESCAN {
            print(rec.pass());
            walked = Instant::now();
            walk = false;
        } else {
            print(rec.pass_quiet());
        }
        let woke = match records::sleep(&signals, &mut changes, interval, began.elapsed()) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("capad: wait: {e}");
                return ExitCode::from(1);
            }
        };
        began = Instant::now();
        match woke {
            Woke::Interval => {}
            Woke::Changed(since) => began = since,
            Woke::Signal(Signal::Reload) => match Reconciler::load(path) {
                Ok(mut next) => {
                    print(next.adopt(&mut rec));
                    rec = next;
                    walk = true;
                    eprintln!("capad: reloaded {path}");
                }
                Err(e) => eprintln!("capad: reload refused, keeping the old file: {e}"),
            },
            Woke::Signal(Signal::Stop) => {
                print(rec.restore());
                return ExitCode::SUCCESS;
            }
        }
    }
}
