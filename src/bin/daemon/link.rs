//! BlueZ link + state refresher.
//!
//! Polls BlueZ via `bluetoothctl` on a slow cadence to keep the cached
//! `DeviceState` in sync with reality — connection state, name, address,
//! capabilities, trust, RSSI. Audio side gets refreshed at the same time
//! out of PipeWire.
//!
//! The proper AAP/L2CAP loop will live alongside this once the byte
//! captures land; until then battery/in-ear/buttons show no live data
//! when the daemon is up (the rest of the snapshot is real).

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::time::sleep;
use tracing::{debug, info, warn};

use podctl::{
    Capabilities, Event, Response, audio, bluez, caps::Model, ipc::ErrorCode, model::PairedDevice,
};

use super::{Daemon, aap::AapTask};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// After the AAP link breaks, BlueZ usually reports the disconnect a
/// moment later; until the next poll `status` would show the old state.
const LINK_DROP_SETTLE: Duration = Duration::from_millis(300);

/// Wait after a BlueZ connect edge before the first L2CAP attempt — the
/// device is usually still bringing up its profiles.
const AAP_SETTLE: Duration = Duration::from_millis(800);
/// First and last delay of the respawn backoff after the AAP thread dies.
const AAP_RETRY_BASE: Duration = Duration::from_secs(2);
const AAP_RETRY_MAX: Duration = Duration::from_secs(60);
/// A task that survived this long counts as healthy — the next failure
/// starts a fresh backoff streak rather than continuing the old one.
const AAP_HEALTHY_AFTER: Duration = Duration::from_secs(30);
/// How long a live AAP link may report no battery at all before we ask
/// the device to re-send its state dump.
const BATTERY_GRACE: Duration = Duration::from_secs(6);
/// Re-subscribes to try before recycling the socket outright.
const RESUBSCRIBE_TRIES: u32 = 2;
/// Socket recycles per connected period. Two is enough to cover a dump
/// that got lost; more would just be a reconnect loop against buds that
/// genuinely have nothing to say (asleep in a closed case).
const RECYCLE_LIMIT: u32 = 2;

pub async fn run(daemon: Arc<Daemon>) {
    info!(
        "link task: polling BlueZ + PipeWire every {:?}",
        POLL_INTERVAL
    );
    // The BLE listener only runs while the classic link is down: that is
    // when the case can open without us hearing about it.
    let (scan_tx, scan_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(super::scan::run(Arc::clone(&daemon), scan_rx));
    let mut prev_addr: Option<String> = None;
    // The last address seen at all. `prev_addr` is cleared whenever no
    // device is there, and between two pairs there is almost always a
    // poll without one — so it cannot tell "other AirPods" from "the
    // same ones back again".
    let mut last_seen: Option<String> = None;
    let mut prev_connected = false;
    let mut aap = AapSupervisor::default();
    let sound = Arc::clone(&daemon.sound);
    // A link that was already up when the daemon started is no new
    // connection; announcing it pops the bubble on every restart.
    let mut first_poll = true;
    loop {
        // BlueZ + PipeWire calls are sync subprocess work; park them on
        // a blocking thread so we don't stall the runtime if pactl is slow.
        let sound = Arc::clone(&sound);
        let refresh = tokio::task::spawn_blocking(move || snapshot_now(&sound))
            .await
            .ok();
        if let Some(snap) = refresh {
            let prev_addr_for_event = prev_addr.clone();
            let snap_addr = snap.address.clone();
            let snap_connected = snap.connected;
            let mut resync = false;
            // Preserve cached AAP-derived fields — the BlueZ snapshot
            // doesn't know about them. Dropping `case_lid_open` here made
            // every battery frame after a poll re-announce the lid edge.
            {
                let mut s = daemon.state.write().await;
                let cached_battery = s.battery;
                let cached_battery_at = s.battery_at;
                let cached_aap = s.aap_linked;
                let cached_in_ear = s.in_ear;
                let cached_lid = s.case_lid_open;
                let cached_presses = s.press_counts.clone();
                let cached_settings = s.settings.clone();
                let mut cached_info = s.info.clone();
                // Each connect brings the number of one bud only, so they
                // are kept until other AirPods turn up, not just a link.
                let other_device =
                    match (&snap.address, s.address.as_deref().or(last_seen.as_deref())) {
                        (Some(new), Some(old)) => old != new.as_str(),
                        _ => false,
                    };
                if other_device {
                    // Model numbers, firmware and serials all belong to
                    // the pair that reported them. Carrying them over
                    // showed another pair's numbers and could flip the
                    // variant that two A-numbers tell apart.
                    cached_info = podctl::DeviceInfo::default();
                }
                let cached_caps = s.capabilities;
                let had_model = cached_caps.model != Model::Unknown;
                *s = snap;
                s.battery = cached_battery;
                s.battery_at = cached_battery_at;
                s.aap_linked = cached_aap;
                s.in_ear = cached_in_ear;
                s.info = cached_info;
                s.case_lid_open = cached_lid;
                s.press_counts = cached_presses;
                s.settings = cached_settings;
                // Capabilities are sticky: one bad `bluetoothctl` poll
                // returns no device → Unknown caps, which would make the
                // daemon reject set_mode/set_conv (require_caps) and the
                // UI show "unknown model". Keep the resolved model until
                // a *different* known one replaces it. (A real unpair
                // leaves a stale label until restart — acceptable vs the
                // flapping this prevents.)
                if !other_device && had_model && s.capabilities.model == Model::Unknown {
                    s.capabilities = cached_caps;
                }
                // For a model with no table row the capabilities are
                // learned from the device's own settings dump. BlueZ
                // hands back the bare row every poll, which would throw
                // that away — but only for the same pair.
                if !other_device
                    && s.capabilities.model == Model::Unknown
                    && cached_caps.model == Model::Unknown
                {
                    s.capabilities = cached_caps;
                }
                // Two variants can share a product code, and only the
                // A-number from the AAP link tells them apart. BlueZ
                // does not know it, so the poll would undo it.
                let refined = s.capabilities.model.refine(&s.info.model_numbers);
                if refined != s.capabilities.model {
                    s.capabilities = refined.capabilities();
                }
                Daemon::touch(&mut s);
                if let Some(addr) = &s.address {
                    if prev_addr.as_deref() != Some(addr.as_str()) || s.connected != prev_connected
                    {
                        // Found at startup or after a pairing without
                        // connecting: no event covers that, and a tray
                        // that asked before would say "Not paired".
                        resync = prev_addr.as_deref() != Some(addr.as_str())
                            && (!s.connected || first_poll);
                        prev_addr = Some(addr.clone());
                        last_seen = Some(addr.clone());
                        prev_connected = s.connected;
                        if s.connected {
                            // Reads and may write a file; off the runtime
                            // like every other BlueZ call here.
                            let addr = addr.clone();
                            let _ =
                                tokio::task::spawn_blocking(move || bluez::remember_primary(&addr))
                                    .await;
                        }
                        if s.connected && !first_poll {
                            // A duck from a session that was cut short
                            // is undone as soon as the sink is back.
                            let d = Arc::clone(&daemon);
                            tokio::spawn(async move { d.media.recover_duck().await });
                            let _ = daemon.events.send(Event::Connected {
                                name: s.name.clone().unwrap_or_default(),
                                address: addr.clone(),
                            });
                        } else if prev_addr_for_event.is_some() {
                            let _ = daemon.events.send(Event::Disconnected);
                        }
                    }
                } else if prev_addr.is_some() {
                    prev_addr = None;
                    prev_connected = false;
                    let _ = daemon.events.send(Event::Disconnected);
                }
            }
            if resync {
                daemon.resync();
            }
            first_poll = false;
            let _ = scan_tx.send(snap_addr.is_some() && !snap_connected);
            daemon.media.set_address(snap_addr.clone()).await;
            daemon.media.watchdog().await;
            if snap_connected {
                daemon.media.note_playback().await;
            }
            // Spawn, restart or stop the AAP loop.
            aap.sync(&daemon, &snap_addr, snap_connected).await;
            aap.watchdog(&daemon).await;
        }
        // Also after a BlueZ call that came back empty: a status waiting
        // for the first poll is better off with that answer than with
        // the full timeout.
        daemon.mark_polled();
        tokio::select! {
            _ = sleep(POLL_INTERVAL) => {}
            _ = daemon.link_wake.notified() => sleep(LINK_DROP_SETTLE).await,
        }
    }
}

/// Keeps the AAP worker alive for as long as BlueZ says we are
/// connected.
///
/// Previously the task was spawned once per connect edge and never
/// looked at again. Two everyday cases left the slot holding a dead
/// thread — an L2CAP connect that lost the race with the device's own
/// profile setup, and a socket the AirPods dropped while the ACL link
/// stayed up. Either way the daemon kept reporting "connected" with an
/// empty battery until the user disconnected by hand. Now a finished
/// thread is reaped and respawned under an exponential backoff.
#[derive(Default)]
struct AapSupervisor {
    task: Option<AapTask>,
    started: Option<Instant>,
    /// Consecutive failures; drives the respawn delay.
    fails: u32,
    retry_at: Option<Instant>,
    /// Set while the link is up but no battery component has arrived —
    /// the deadline after which we re-ask the device.
    battery_due: Option<Instant>,
    resubscribes: u32,
    recycles: u32,
    /// The state holds values from a link that may be gone. A task that
    /// dies on its own is reaped before the poll sees the disconnect, so
    /// `task` alone can't say whether `stop` still has to clear them.
    linked: bool,
}

impl AapSupervisor {
    async fn sync(&mut self, daemon: &Arc<Daemon>, addr: &Option<String>, connected: bool) {
        self.reap();
        match (addr, connected) {
            (Some(mac), true) => {
                if self.task.is_some() {
                    return;
                }
                if self.retry_at.is_some_and(|t| Instant::now() < t) {
                    return;
                }
                if self.fails == 0 {
                    // Fresh connect edge: let the device settle first.
                    // On a retry the backoff has already provided the gap.
                    sleep(AAP_SETTLE).await;
                }
                self.spawn(daemon, mac);
            }
            _ => self.stop(daemon).await,
        }
    }

    fn spawn(&mut self, daemon: &Arc<Daemon>, mac: &str) {
        info!(attempt = self.fails + 1, "starting AAP task");
        self.task = Some(super::aap::spawn(daemon.clone(), mac.to_string()));
        self.started = Some(Instant::now());
        self.linked = true;
        self.retry_at = None;
        self.battery_due = Some(Instant::now() + BATTERY_GRACE);
        self.resubscribes = 0;
    }

    /// Drop the AAP socket so the next `sync` opens a fresh one.
    ///
    /// Observed on a live Pro 2: the L2CAP connect succeeds, our
    /// handshake and subscribe both write cleanly, and the device then
    /// sends nothing at all — not even the handshake reply — for as long
    /// as the socket stays open. Re-subscribing on that socket changes
    /// nothing; reconnecting produces the full ~34-frame dump, battery
    /// included, within a second.
    async fn recycle(&mut self, reason: &str) {
        let Some(task) = self.task.take() else {
            return;
        };
        self.recycles += 1;
        warn!(reason, recycle = self.recycles, "recycling the AAP socket");
        // Not awaited: the worker needs until its read timeout to
        // notice, and this loop has a disconnect to see to.
        tokio::task::spawn_blocking(move || task.shutdown());
        self.started = None;
        self.battery_due = None;
        // Reconnect on the next poll rather than inheriting the failure
        // backoff — this is a deliberate restart, not a crash.
        self.fails = 0;
        self.retry_at = None;
    }

    /// Collect a worker thread that has already returned and schedule the
    /// next attempt.
    fn reap(&mut self) {
        if !self.task.as_ref().is_some_and(AapTask::is_finished) {
            return;
        }
        let lived = self.started.map(|t| t.elapsed()).unwrap_or_default();
        if let Some(task) = self.task.take() {
            task.shutdown();
        }
        self.started = None;
        self.battery_due = None;
        // A long-lived session that ends is a normal drop, not a failing
        // one — restart it promptly instead of inheriting an old streak.
        if lived >= AAP_HEALTHY_AFTER {
            self.fails = 0;
        }
        self.fails = self.fails.saturating_add(1);
        let delay = backoff(self.fails);
        warn!(
            ?lived,
            ?delay,
            fails = self.fails,
            "AAP task exited — will retry"
        );
        self.retry_at = Some(Instant::now() + delay);
    }

    async fn stop(&mut self, daemon: &Arc<Daemon>) {
        self.fails = 0;
        self.retry_at = None;
        self.battery_due = None;
        self.resubscribes = 0;
        self.recycles = 0;
        if let Some(task) = self.task.take() {
            tokio::task::spawn_blocking(move || task.shutdown());
        }
        self.started = None;
        if !std::mem::take(&mut self.linked) {
            return;
        }
        // Clear the AAP-derived state — values are stale once the link
        // drops. `case_lid_open` goes with them: leaving it at `Some(true)`
        // would swallow the lid edge on the next connect, and with it the
        // popup that edge triggers.
        daemon.media.link_dropped().await;
        let mut s = daemon.state.write().await;
        s.battery = podctl::Battery::default();
        s.battery_at = None;
        s.in_ear = podctl::InEar::default();
        s.case_lid_open = None;
        // Settings too: they come from the device's own dump, and the
        // next pair may answer differently. Ear detection and the mic
        // mode are the exception — podctl remembers those itself.
        s.settings = podctl::config::load().pod_settings();
        Daemon::touch(&mut s);
    }

    /// The AirPods only push battery on change and once after subscribing.
    /// If that one dump is lost — a frame dropped during profile setup, a
    /// resubscribe the device ignored while busy — nothing ever refills
    /// it and the tray/popup show "—" for the whole session. Ask again.
    async fn watchdog(&mut self, daemon: &Arc<Daemon>) {
        if self.task.is_none() {
            return;
        }
        let known = {
            let s = daemon.state.read().await;
            s.battery.any_known()
        };
        if known {
            self.battery_due = None;
            self.resubscribes = 0;
            self.recycles = 0;
            return;
        }
        let Some(due) = self.battery_due else {
            self.battery_due = Some(Instant::now() + BATTERY_GRACE);
            return;
        };
        if Instant::now() < due {
            return;
        }
        if self.resubscribes < RESUBSCRIBE_TRIES {
            self.resubscribes += 1;
            match daemon.aap_resubscribe().await {
                Ok(()) => info!(
                    attempt = self.resubscribes,
                    "battery missing — re-subscribed"
                ),
                Err(e) => debug!(error = %e, "battery watchdog re-subscribe failed"),
            }
            self.battery_due = Some(Instant::now() + BATTERY_GRACE);
            return;
        }
        // Subscribing again didn't help. A socket that has produced no
        // frames at all is wedged — only a new connection revives it.
        if self.recycles < RECYCLE_LIMIT {
            let silent = self.task.as_ref().is_some_and(|t| t.frames() == 0);
            let reason = if silent {
                "no frames at all"
            } else {
                "no battery"
            };
            self.recycle(reason).await;
            return;
        }
        // Out of options. Stop poking; the next connect edge, or any
        // frame the device sends on its own, starts over.
        self.battery_due = None;
    }
}

fn backoff(fails: u32) -> Duration {
    AAP_RETRY_BASE
        .saturating_mul(1u32 << fails.saturating_sub(1).min(6))
        .min(AAP_RETRY_MAX)
}

/// Build a full DeviceState by querying BlueZ + PipeWire right now.
/// Returns the default (everything empty) when no AirPods are paired.
fn snapshot_now(sound: &audio::Watched) -> podctl::DeviceState {
    let mut s = podctl::DeviceState::default();
    if let Some(dev) = bluez::primary_airpods() {
        s.address = Some(dev.address.clone());
        s.name = Some(dev.name.clone());
        s.connected = dev.connected;
        s.capabilities = dev.capabilities();
        s.bluetooth = bluez::bt_state(&dev);
    } else {
        s.capabilities = Capabilities::default();
    }
    s.audio = match s.address.clone() {
        Some(addr) => sound.snapshot(&addr),
        None => Default::default(),
    };
    s.updated_at = now_secs();
    debug!(
        connected = s.connected,
        addr = s.address.as_deref().map(redact_mac).unwrap_or_default(),
        "snapshot refreshed"
    );
    s
}

/// Apple-OUI only — keep the vendor visible in logs, drop the device-unique bytes.
fn redact_mac(mac: &str) -> String {
    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() == 6 {
        format!("{}:{}:{}:**:**:**", parts[0], parts[1], parts[2])
    } else {
        "<mac>".into()
    }
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// Request-side helpers: daemon dispatch calls into these for BlueZ ops.
// They shell out via `podctl::bluez` and update cached state on success.

pub async fn bt_connect(daemon: &Daemon) -> Response {
    let Some(addr) = daemon.state.read().await.address.clone() else {
        return Response::err("no AirPods paired — run 'podctl pair' first.");
    };
    match tokio::task::spawn_blocking(move || bluez::connect(&addr)).await {
        Ok(Ok(())) => {
            let mut s = daemon.state.write().await;
            s.connected = true;
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("connect task: {e}")),
    }
}

pub async fn bt_disconnect(daemon: &Daemon) -> Response {
    let Some(addr) = daemon.state.read().await.address.clone() else {
        return Response::err("no AirPods paired.");
    };
    match tokio::task::spawn_blocking(move || bluez::disconnect(&addr)).await {
        Ok(Ok(())) => {
            let mut s = daemon.state.write().await;
            s.connected = false;
            Daemon::touch(&mut s);
            let _ = daemon.events.send(Event::Disconnected);
            Response::ok_done()
        }
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("disconnect task: {e}")),
    }
}

pub async fn bt_pair(_daemon: &Daemon, address: Option<String>, yes: bool) -> Response {
    let res = tokio::task::spawn_blocking(move || podctl::bluez::pair_choice(address, yes)).await;
    match res {
        Ok(Ok(())) => Response::ok_done(),
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("pair task: {e}")),
    }
}

/// Without an address: the pair the daemon is on. With one: that pair,
/// which may be a second pair the daemon is not watching — then the
/// state it holds is about the other pair and has to stay.
pub async fn bt_unpair(daemon: &Daemon, address: Option<String>) -> Response {
    let known = daemon.state.read().await.address.clone();
    let Some(addr) = address.or(known.clone()) else {
        return Response::err("nothing to unpair.");
    };
    let ours = known.as_deref() == Some(addr.as_str());
    match tokio::task::spawn_blocking(move || bluez::unpair(&addr)).await {
        Ok(Ok(())) => {
            if ours {
                let mut s = daemon.state.write().await;
                *s = podctl::DeviceState::default();
                Daemon::touch(&mut s);
            }
            Response::ok_done()
        }
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("unpair task: {e}")),
    }
}

pub async fn bt_list() -> Response {
    let res = tokio::task::spawn_blocking(|| {
        bluez::paired_airpods().map(|v| {
            v.iter()
                .map(bluez::to_paired_device)
                .collect::<Vec<PairedDevice>>()
        })
    })
    .await;
    match res {
        Ok(Ok(items)) => Response::ok_list(items),
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("list task: {e}")),
    }
}

pub async fn bt_set_trusted(daemon: &Daemon, on: bool) -> Response {
    let Some(addr) = daemon.state.read().await.address.clone() else {
        return Response::err("no AirPods paired.");
    };
    match tokio::task::spawn_blocking(move || bluez::set_trusted(&addr, on)).await {
        Ok(Ok(())) => {
            let mut s = daemon.state.write().await;
            s.bluetooth.trusted = on;
            s.bluetooth.auto_connect = on;
            Daemon::touch(&mut s);
            Response::ok_done()
        }
        Ok(Err(e)) => Response::err_code(bluez::error_code_for(&e.to_string()), format!("{e}")),
        Err(e) => Response::err_code(ErrorCode::Internal, format!("trust task: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_then_caps() {
        assert_eq!(backoff(1), AAP_RETRY_BASE);
        assert_eq!(backoff(2), AAP_RETRY_BASE * 2);
        assert_eq!(backoff(3), AAP_RETRY_BASE * 4);
        // Saturates rather than overflowing the shift or the Duration.
        assert_eq!(backoff(7), AAP_RETRY_MAX);
        assert_eq!(backoff(u32::MAX), AAP_RETRY_MAX);
        // fails is never 0 at a call site, but it must not panic there.
        assert_eq!(backoff(0), AAP_RETRY_BASE);
    }

    #[test]
    fn redact_keeps_only_the_oui() {
        assert_eq!(redact_mac("AA:BB:CC:DD:EE:FF"), "AA:BB:CC:**:**:**");
        assert_eq!(redact_mac("garbage"), "<mac>");
    }
}
