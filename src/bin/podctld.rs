mod daemon;

use std::sync::Arc;

use tokio::signal::unix::{SignalKind, signal};
use tracing::info;

use daemon::Daemon;

/// Printed for --help and for an argument the daemon does not know.
/// Without this it took anything and started regardless, so a mistyped
/// `podctld --help` quietly ran a second daemon.
const USAGE: &str = "\
podctld — the podctl daemon

It takes no arguments of its own; the settings live in daemon.toml.

    -h, --help       this text
    -V, --version    version and protocol

Start it through systemd:

    systemctl --user enable --now podctld

Settings:  $XDG_CONFIG_HOME/podctl/daemon.toml
Socket:    $XDG_RUNTIME_DIR/podctl.sock
Log level: PODCTL_LOG (for instance PODCTL_LOG=debug)
";

// One worker per core is far more than a few local sockets need; the
// blocking work (bluetoothctl, pactl, the AAP socket) has its own threads.
const WORKERS: usize = 2;

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .enable_all()
        .build()
}

fn main() -> anyhow::Result<()> {
    runtime()?.block_on(run())
}

async fn run() -> anyhow::Result<()> {
    if let Some(arg) = std::env::args().nth(1) {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                println!(
                    "podctld {} (protocol {})",
                    env!("CARGO_PKG_VERSION"),
                    podctl::ipc::PROTO
                );
                return Ok(());
            }
            other => {
                eprintln!("podctld: unknown argument: {other}");
                eprint!("{USAGE}");
                std::process::exit(64);
            }
        }
    }

    podctl::logging::init("info");

    info!("podctld starting");

    let daemon = Arc::new(Daemon::new());

    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move {
            d.link_loop().await;
        });
    }

    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.battery_loop().await });
    }

    let serve = {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.serve().await })
    };

    // A volume left ducked by a session that was killed, before
    // anything else happens.
    {
        let d = Arc::clone(&daemon);
        tokio::spawn(async move { d.recover_duck().await });
    }

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = sigterm.recv() => info!("SIGTERM — shutting down"),
        _ = sigint.recv()  => info!("SIGINT — shutting down"),
        r = serve => return r.unwrap_or_else(|e| Err(anyhow::anyhow!(e))),
    }

    // Asked for politely, so the duck does not outlive us.
    daemon.undo_duck().await;
    let _ = std::fs::remove_file(podctl::socket_path());
    info!("podctld stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_runtime_keeps_two_workers_and_runs_tasks() {
        let rt = super::runtime().expect("runtime");
        assert_eq!(rt.metrics().num_workers(), super::WORKERS);
        let n = rt.block_on(async { tokio::spawn(async { 7 }).await.expect("task") });
        assert_eq!(n, 7);
    }
}
