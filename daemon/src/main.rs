//! Start-up order matters: open what we need, give up all power, then start working.

use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use usagelensd::api;
use usagelensd::app::App;
use usagelensd::broker::{self, Client};
use usagelensd::config::Config;
use usagelensd::guard;
use usagelensd::history::History;
use usagelensd::model::Roots;
use usagelensd::sandbox::{lock_down, Role};
use usagelensd::store::{Cache, OffSwitch, Store};
use usagelensd::sys;

const USAGE: &str = "usage: usagelensd [--data DIR] [--socket PATH] [--emhttp DIR] [--check]";

struct Args {
    data: PathBuf,
    socket: PathBuf,
    roots: Roots,
    /// Only test that the kernel supports the lock-down, then exit.
    check: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        data: "/boot/config/plugins/usagelens".into(),
        socket: "/var/run/usagelens/usagelens.sock".into(),
        roots: Roots::default(),
        check: false,
    };
    let mut list = std::env::args().skip(1);
    while let Some(arg) = list.next() {
        let mut value = || list.next().map(PathBuf::from).ok_or(USAGE);
        match arg.as_str() {
            "--data" => args.data = value()?,
            "--socket" => args.socket = value()?,
            "--emhttp" => args.roots.emhttp = value()?,
            "--check" => args.check = true,
            _ => return Err(USAGE.into()),
        }
    }
    Ok(args)
}

fn run() -> Result<(), String> {
    let args = parse_args()?;
    if args.check {
        return lock_down(Role::Main {
            inspect_processes: true,
        });
    }
    let text = std::fs::read_to_string(args.data.join("usagelens.cfg")).unwrap_or_default();
    let config = Config::parse(&text);

    // Still single-threaded and root. The brokers get none of the files opened below. The second
    // one only checks that Docker still answers while the first is busy.
    let failed = |e| format!("starting broker: {e}");
    let docker = sys::fork_with(broker::serve, &[]).map_err(failed)?;
    let probe = sys::fork_with(broker::serve, &[&docker]).map_err(failed)?;
    let switch = OffSwitch::open(&args.data).map_err(|e| e.to_string())?;
    let mut store = Store::open(&args.data)
        .map_err(|e| format!("opening history in {}: {e}", args.data.display()))?;
    let cache = Cache::open(&args.socket.with_file_name("scans.bin"))
        .map_err(|e| format!("opening the scan cache: {e}"))?;
    let listener = UnixListener::bind(&args.socket)
        .map_err(|e| format!("binding {}: {e}", args.socket.display()))?;
    lock_down(Role::Main {
        inspect_processes: config.estimate_shares,
    })?;

    sys::catch_stop_signals();
    let history = match store.load() {
        None => None,
        // Saving would replace it, so leave it for the version that can read it.
        Some(bytes) => Some(
            History::decode(&bytes)
                .filter(History::is_consistent)
                .ok_or("the saved history comes from another version; it was not touched")?,
        ),
    };
    let app = App::new(config, args.roots, history.unwrap_or_default());
    app.guard.keep_note(switch);
    app.restore_scans(&cache);
    eprintln!("running read-only; the kernel now refuses any change to files");
    let (hangs, notes) = std::sync::mpsc::channel();
    std::thread::scope(|threads| {
        threads.spawn(|| app.guard.write_note(notes));
        threads.spawn(|| app.guard.watch(hangs, sys::stopping));
        threads.spawn(|| {
            let client = Client::new(probe);
            app.guard
                .probe_docker(client, broker::docker_id, guard::PROBE);
        });
        for _ in 0..api::WORKERS {
            threads.spawn(|| api::serve(&app, &listener));
        }
        threads.spawn(|| app.run_scanner(&cache));
        threads.spawn(|| app.run_docker(Client::new(docker)));
        app.run_sampler(store);
        app.guard.finish_note();
        // Other threads may be waiting on a disk or a socket; they hold nothing worth saving.
        std::process::exit(0)
    })
}

fn main() {
    // First of all, because even an error message could end up in a file we were handed.
    if sys::drop_inherited_files().is_err() {
        std::process::exit(1);
    }
    if let Err(e) = run() {
        eprintln!("not starting: {e}");
        std::process::exit(1);
    }
}
