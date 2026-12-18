use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::model::{AudioState, Profile};

#[derive(Clone, Debug)]
pub struct SinkInfo {
    pub name: String,
    pub address: String,
    pub id: u32,
    pub is_default: bool,
    /// PipeWire reports `RUNNING` while the sink carries audio; idle
    /// and suspended sinks carry none.
    pub running: bool,
}

/// What one read of the sound server found. `state` is what `snapshot`
/// reports; the sink and its running flag come out of the same
/// `pactl list sinks short` and used to be fetched again on their own.
#[derive(Clone, Debug, Default)]
pub struct Reading {
    pub state: AudioState,
    pub sink: Option<SinkInfo>,
}

#[derive(Clone, Debug)]
pub struct CardInfo {
    pub name: String,
    pub address: String,
    pub active_profile: String,
    pub profiles: Vec<String>,
    pub codec: Option<String>,
}

/// PipeWire and PulseAudio name a device's sink and card after its
/// address: `bluez_output.AA_BB_CC_DD_EE_01.1` (the suffix differs
/// between WirePlumber versions), `bluez_card.AA_BB_CC_DD_EE_01`.
fn bluez_prefix(kind: &str, addr: &str) -> String {
    format!("{kind}.{}.", addr.replace(':', "_"))
}

/// The sink of the device at `addr`, or `None` when it has none — it is
/// disconnected, or its card sits in the `off` profile.
pub fn sink_for(addr: &str) -> Option<SinkInfo> {
    let default = default_sink_name().ok();
    let out = pactl(&["list", "sinks", "short"]).ok()?;
    pick_sink(&out, addr, default.as_deref())
}

fn pick_sink(out: &str, addr: &str, default: Option<&str>) -> Option<SinkInfo> {
    let want = bluez_prefix("bluez_output", addr);
    for line in out.lines() {
        let cols: Vec<&str> = line.split('\t').collect();
        let Some(id) = cols.first().and_then(|c| c.parse::<u32>().ok()) else {
            continue;
        };
        let name = cols.get(1)?.to_string();
        if !name.starts_with(&want) {
            continue;
        }
        return Some(SinkInfo {
            name: name.clone(),
            address: addr.to_string(),
            id,
            is_default: default == Some(name.as_str()),
            running: cols.last() == Some(&"RUNNING"),
        });
    }
    None
}

/// The card of the device at `addr`. Looked up by name rather than
/// through its sink: in the `off` profile there is no sink, and deriving
/// one from the other left `profile`, `codec` and `latency` with
/// "no AirPods card found" and no way back.
pub fn card_for(addr: &str) -> Option<CardInfo> {
    let target = format!("bluez_card.{}", addr.replace(':', "_"));
    let out = pactl(&["list", "cards"]).ok()?;
    let mut card = parse_card_block(&out, &target)?;
    if card.codec.is_none() {
        // The plain `a2dp-sink` profile doesn't name its codec, and it
        // is not always AAC — without AAC built in, PipeWire runs SBC
        // in it.
        card.codec = running_codec(addr);
    }
    Some(card)
}

/// What the sink of the device at `addr` is actually encoding with.
fn running_codec(addr: &str) -> Option<String> {
    let out = pactl(&["list", "sinks"]).ok()?;
    parse_sink_codec(&out, addr)
}

fn parse_sink_codec(out: &str, addr: &str) -> Option<String> {
    let want = bluez_prefix("bluez_output", addr);
    let mut ours = false;
    for line in out.lines() {
        if line.starts_with("Sink #") {
            ours = false;
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(name) = trimmed.strip_prefix("Name:") {
            ours = name.trim().starts_with(&want);
            continue;
        }
        if ours
            && let Some(v) = trimmed.strip_prefix("api.bluez5.codec")
            && let Some(v) = v.trim().strip_prefix('=')
        {
            let codec = v.trim().trim_matches('"').to_ascii_lowercase();
            if !codec.is_empty() {
                return Some(codec);
            }
        }
    }
    None
}

fn parse_card_block(out: &str, target: &str) -> Option<CardInfo> {
    let mut current: Vec<String> = Vec::new();
    let mut blocks: Vec<Vec<String>> = Vec::new();
    for line in out.lines() {
        if line.starts_with("Card #") && !current.is_empty() {
            blocks.push(std::mem::take(&mut current));
        }
        current.push(line.to_string());
    }
    if !current.is_empty() {
        blocks.push(current);
    }

    for block in blocks {
        let name_line = block.iter().find(|l| l.trim_start().starts_with("Name:"))?;
        let name = name_line
            .trim_start()
            .trim_start_matches("Name:")
            .trim()
            .to_string();
        if name != target {
            continue;
        }
        let address = extract_address(&name)?;
        let active_profile = block
            .iter()
            .find(|l| l.trim_start().starts_with("Active Profile:"))
            .map(|l| {
                l.trim_start()
                    .trim_start_matches("Active Profile:")
                    .trim()
                    .to_string()
            })
            .unwrap_or_default();
        let mut profiles = Vec::new();
        let mut in_profiles = false;
        for line in &block {
            if line.trim_start().starts_with("Profiles:") {
                in_profiles = true;
                continue;
            }
            if in_profiles {
                if !line.starts_with("\t\t") && !line.starts_with("        ") {
                    break;
                }
                if let Some(idx) = line.find(':') {
                    let n = line[..idx].trim().to_string();
                    if !n.is_empty() {
                        profiles.push(n);
                    }
                }
            }
        }
        let codec = extract_codec(&active_profile);
        return Some(CardInfo {
            name,
            address,
            active_profile,
            profiles,
            codec,
        });
    }
    None
}

fn extract_address(name: &str) -> Option<String> {
    let body = name
        .strip_prefix("bluez_output.")
        .or_else(|| name.strip_prefix("bluez_card."))?;
    let mac = body.split('.').next()?;
    let with_colons = mac.replace('_', ":");
    if with_colons.len() == 17 && with_colons.chars().filter(|c| *c == ':').count() == 5 {
        Some(with_colons)
    } else {
        None
    }
}

fn extract_codec(profile: &str) -> Option<String> {
    profile.strip_prefix("a2dp-sink-").map(|s| s.to_string())
}

pub fn default_sink_name() -> anyhow::Result<String> {
    Ok(pactl(&["get-default-sink"])?.trim().to_string())
}

pub fn set_volume(sink: &SinkInfo, percent: u8) -> anyhow::Result<()> {
    pactl(&["set-sink-volume", &sink.name, &format!("{percent}%")])?;
    Ok(())
}

/// Volume in tenths of a percent, for fades finer than whole steps.
/// Written as a raw PulseAudio value (65536 = 100 %) so no decimal
/// separator is involved.
pub fn set_volume_tenths(sink: &SinkInfo, tenths: u16) -> anyhow::Result<()> {
    let raw = u32::from(tenths) * 65536 / 1000;
    pactl(&["set-sink-volume", &sink.name, &raw.to_string()])?;
    Ok(())
}

pub fn set_muted(sink: &SinkInfo, muted: bool) -> anyhow::Result<()> {
    pactl(&["set-sink-mute", &sink.name, if muted { "1" } else { "0" }])?;
    Ok(())
}

pub fn set_default(sink: &SinkInfo) -> anyhow::Result<()> {
    pactl(&["set-default-sink", &sink.name])?;
    Ok(())
}

pub fn set_profile(card: &CardInfo, kind: Profile) -> anyhow::Result<()> {
    let target = pick_profile(card, kind)?;
    pactl(&["set-card-profile", &card.name, &target])?;
    Ok(())
}

fn pick_profile(card: &CardInfo, kind: Profile) -> anyhow::Result<String> {
    let prefs: &[&str] = match kind {
        Profile::HighQuality => &[
            "a2dp-sink",
            "a2dp-sink-aac",
            "a2dp-sink-sbc_xq",
            "a2dp-sink-sbc",
        ],
        Profile::Headset => &[
            "headset-head-unit",
            "headset-head-unit-msbc",
            "headset-head-unit-cvsd",
        ],
        Profile::Off => &["off"],
    };
    for pref in prefs {
        if card.profiles.iter().any(|p| p == pref) {
            return Ok((*pref).to_string());
        }
    }
    anyhow::bail!(
        "no matching profile for '{}' (available: {})",
        kind.as_str(),
        card.profiles.join(", ")
    )
}

pub fn set_codec(card: &CardInfo, codec: &str) -> anyhow::Result<()> {
    let codec = codec.trim().to_ascii_lowercase();
    let target = format!("a2dp-sink-{codec}");
    if !card.profiles.contains(&target) {
        // The codec the plain `a2dp-sink` profile runs has no profile of
        // its own to switch to — it is already the one asked for.
        if card.codec.as_deref() == Some(codec.as_str()) {
            return Ok(());
        }
        anyhow::bail!(
            "codec '{codec}' not available (try one of: {})",
            available_codecs(card).join(", ")
        );
    }
    pactl(&["set-card-profile", &card.name, &target])?;
    Ok(())
}

pub fn available_codecs(card: &CardInfo) -> Vec<String> {
    let mut out: Vec<String> = card
        .profiles
        .iter()
        .filter_map(|p| p.strip_prefix("a2dp-sink-").map(|c| c.to_string()))
        .collect();
    if let Some(running) = &card.codec
        && !out.iter().any(|c| c == running)
    {
        out.push(running.clone());
    }
    out.sort();
    out.dedup();
    out
}

pub fn set_latency_offset(card: &CardInfo, ms: i32) -> anyhow::Result<()> {
    let usec = (ms as i64).saturating_mul(1_000).to_string();
    let _ = pactl(&[
        "set-port-latency-offset",
        &card.name,
        "headphone-output",
        &usec,
    ]);
    let _ = pactl(&[
        "set-port-latency-offset",
        &card.name,
        "headphone-hf-output",
        &usec,
    ]);
    Ok(())
}

pub fn snapshot(addr: &str) -> AudioState {
    read(addr, &mut pactl).0.state
}

/// What `snapshot` reports, and whether every `pactl` call it made went
/// through. A failed call leaves a field empty, which looks the same as
/// "no AirPods sink" — the flag is what tells the two apart.
fn read(addr: &str, run: &mut dyn FnMut(&[&str]) -> anyhow::Result<String>) -> (Reading, bool) {
    let mut clean = true;
    let mut ask = |args: &[&str]| match run(args) {
        Ok(out) => Some(out),
        Err(_) => {
            clean = false;
            None
        }
    };
    let default = ask(&["get-default-sink"]).map(|d| d.trim().to_string());
    let sink = ask(&["list", "sinks", "short"])
        .as_deref()
        .and_then(|out| pick_sink(out, addr, default.as_deref()));
    let Some(sink) = sink else {
        return (Reading::default(), clean);
    };
    let target = format!("bluez_card.{}", addr.replace(':', "_"));
    let mut card = ask(&["list", "cards"]).and_then(|out| parse_card_block(&out, &target));
    if let Some(c) = card.as_mut()
        && c.codec.is_none()
    {
        c.codec = ask(&["list", "sinks"]).and_then(|out| parse_sink_codec(&out, addr));
    }
    let volume_percent = ask(&["get-sink-volume", &sink.name]).and_then(|o| volume_percent(&o));
    let muted = ask(&["get-sink-mute", &sink.name]).is_some_and(|o| o.contains("yes"));
    let (profile, codec, available) = match &card {
        Some(c) => (
            logical_profile(&c.active_profile),
            c.codec.clone(),
            available_codecs(c),
        ),
        None => (None, None, Vec::new()),
    };
    let state = AudioState {
        volume_percent,
        muted,
        profile,
        codec,
        available_codecs: available,
        is_default_sink: sink.is_default,
        latency_offset_ms: 0,
    };
    let reading = Reading {
        state,
        sink: Some(sink),
    };
    (reading, clean)
}

fn logical_profile(active: &str) -> Option<Profile> {
    if active.is_empty() || active == "off" {
        Some(Profile::Off)
    } else if active.starts_with("a2dp-sink") {
        Some(Profile::HighQuality)
    } else if active.starts_with("headset-head-unit") {
        Some(Profile::Headset)
    } else {
        None
    }
}

fn volume_percent(out: &str) -> Option<u8> {
    let pct = out.split('%').next()?.rsplit([' ', '/']).next()?.trim();
    pct.parse::<u8>().ok().map(|v| v.min(150))
}

fn pactl(args: &[&str]) -> anyhow::Result<String> {
    tracing::debug!(?args, "pactl");
    // pactl's gettext-translated booleans ("Mute: yes" → "Mute: ja" on a
    // German system) and translated mute/profile labels break the parser
    // on non-C locales. Force C across the board.
    let out = Command::new("pactl")
        .env("LC_ALL", "C")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| anyhow::anyhow!("pactl not in PATH? ({e})"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("pactl {:?} failed: {}", args, err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A command that writes raw s16le samples of everything playing to
/// `sink` on stdout. `pw-record` captures the sink directly; PipeWire's
/// pulse `.monitor` source hands `parec` silence for Bluetooth sinks, so
/// that route is only the fallback on a plain PulseAudio box.
pub fn capture_cmd(sink: &str, rate: u32, channels: u32) -> Option<Command> {
    if have("pw-record") {
        let mut c = Command::new("pw-record");
        c.args(["--target", sink])
            .args(["-P", "{ stream.capture.sink=true }"])
            .args(["--format", "s16"])
            .args(["--rate", &rate.to_string()])
            .args(["--channels", &channels.to_string()])
            .arg("-");
        return Some(c);
    }
    if have("parec") {
        let mut c = Command::new("parec");
        c.arg(format!("--device={sink}.monitor"))
            .arg(format!("--rate={rate}"))
            .arg(format!("--channels={channels}"))
            .args(["--format=s16le", "--raw"]);
        return Some(c);
    }
    None
}

fn have(bin: &str) -> bool {
    Command::new(bin)
        .arg("--help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// What to say when there is no sink or card to act on: a missing
/// `pactl` (Debian's `pipewire-pulse` does not bring it along) is a
/// different problem from disconnected AirPods.
pub fn nothing_to_act_on(what: &str) -> String {
    if have_pactl() {
        format!("no AirPods {what} found — connect them first.")
    } else {
        "pactl not found — it comes with pulseaudio-utils on Debian, Ubuntu, Fedora and openSUSE, \
         and with pipewire-pulse on Arch."
            .into()
    }
}

/// Which kind of failure an audio error is. `pactl` missing or failing
/// is a backend problem; a sink that is not there may be there once the
/// AirPods are connected. Every message from this module that comes
/// from `pactl` names it.
pub fn error_code_for(message: &str) -> crate::ipc::ErrorCode {
    if message.contains("pactl") {
        crate::ipc::ErrorCode::Backend
    } else {
        crate::ipc::ErrorCode::Unavailable
    }
}

pub fn have_pactl() -> bool {
    Command::new("pactl")
        .env("LC_ALL", "C")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// How long a cached snapshot is trusted without an event, in case one
/// slipped through the gap while `pactl subscribe` was starting.
const CACHE_MAX_AGE: Duration = Duration::from_secs(30);
/// Wait before `pactl subscribe` is started again after it ended, and
/// the longest that wait grows to when it keeps failing at once.
const RESUBSCRIBE_WAIT: Duration = Duration::from_secs(5);
const RESUBSCRIBE_MAX: Duration = Duration::from_secs(300);

/// A line of `pactl subscribe` that can change what `snapshot` reports:
/// a sink or a card came, changed or went, or the default moved.
fn relevant_event(line: &str) -> bool {
    let Some(what) = line.split(" on ").nth(1) else {
        return false;
    };
    what.starts_with("sink #") || what.starts_with("card #") || what.starts_with("server")
}

/// Counts the audio events of one long-lived `pactl subscribe`.
#[derive(Default)]
struct Feed {
    generation: AtomicU64,
    alive: AtomicBool,
    stop: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Feed {
    fn bump(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    fn child(&self) -> std::sync::MutexGuard<'_, Option<Child>> {
        self.child.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the listener: the thread sees the pipe close and leaves.
    fn shut_down(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(child) = self.child().as_mut() {
            let _ = child.kill();
        }
    }

    fn follow(
        &self,
        mut listener: impl FnMut() -> Command,
        first_wait: Duration,
        max_wait: Duration,
        settled: Duration,
    ) {
        let mut wait = first_wait;
        let mut warned = false;
        while !self.stop.load(Ordering::SeqCst) {
            let started = Instant::now();
            let spawned = listener()
                .env("LC_ALL", "C")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            match spawned {
                Ok(mut child) => {
                    let out = child.stdout.take();
                    *self.child() = Some(child);
                    if self.stop.load(Ordering::SeqCst) {
                        // Shut down between the check above and here.
                        self.shut_down();
                    }
                    if let Some(out) = out {
                        self.bump();
                        self.alive.store(true, Ordering::SeqCst);
                        // Bytes, not `lines()`: a name that is not UTF-8
                        // must not end the listener.
                        for line in BufReader::new(out).split(b'\n').map_while(Result::ok) {
                            if relevant_event(&String::from_utf8_lossy(&line)) {
                                self.bump();
                            }
                        }
                    }
                    self.alive.store(false, Ordering::SeqCst);
                    if let Some(mut child) = self.child().take() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                }
                Err(e) if !warned => {
                    warned = true;
                    tracing::warn!("cannot run `pactl subscribe` ({e}) — polling instead");
                }
                Err(_) => {}
            }
            // A listener that held on for a while was fine; one that
            // dies at once (no sound server, no `pactl`) is not worth a
            // process every few seconds.
            wait = if started.elapsed() > settled {
                first_wait
            } else {
                (wait * 2).min(max_wait)
            };
            std::thread::sleep(wait);
        }
    }
}

struct Cached {
    addr: String,
    generation: u64,
    at: Instant,
    reading: Reading,
}

/// `snapshot` that asks `pactl` again only after the sound server said
/// something changed. Polling every few seconds cost six `pactl`
/// processes a time; this keeps one listening instead. Without a
/// working `pactl subscribe` it reads every time, as `snapshot` does,
/// and a read in which a `pactl` call failed is never kept.
pub struct Watched {
    feed: Arc<Feed>,
    last: Mutex<Option<Cached>>,
}

impl Watched {
    pub fn start() -> Self {
        let feed = Arc::new(Feed::default());
        let f = Arc::clone(&feed);
        let spawned = std::thread::Builder::new()
            .name("pactl-subscribe".into())
            .spawn(move || {
                f.follow(
                    || {
                        let mut c = Command::new("pactl");
                        c.arg("subscribe");
                        c
                    },
                    RESUBSCRIBE_WAIT,
                    RESUBSCRIBE_MAX,
                    CACHE_MAX_AGE,
                )
            });
        if spawned.is_err() {
            tracing::warn!("cannot start the audio listener — polling pactl instead");
        }
        Self {
            feed,
            last: Mutex::new(None),
        }
    }

    pub fn snapshot(&self, addr: &str) -> AudioState {
        self.reading(addr).state
    }

    /// The whole last read, sink and running flag included, so a caller
    /// that only wants those does not start `pactl` of its own.
    pub fn reading(&self, addr: &str) -> Reading {
        self.reading_with(addr, Instant::now(), &mut pactl)
    }

    fn reading_with(
        &self,
        addr: &str,
        now: Instant,
        run: &mut dyn FnMut(&[&str]) -> anyhow::Result<String>,
    ) -> Reading {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        // Read before looking: an event that lands while `read` runs
        // makes the next call read again.
        let generation = self.feed.generation.load(Ordering::SeqCst);
        if self.feed.alive.load(Ordering::SeqCst)
            && let Some(c) = last.as_ref()
            && c.addr == addr
            && c.generation == generation
            && now.saturating_duration_since(c.at) < CACHE_MAX_AGE
        {
            return c.reading.clone();
        }
        let (reading, clean) = read(addr, run);
        *last = clean.then(|| Cached {
            addr: addr.to_string(),
            generation,
            at: now,
            reading: reading.clone(),
        });
        reading
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.feed.shut_down();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CardInfo, available_codecs, error_code_for, nothing_to_act_on, parse_sink_codec, pick_sink,
        set_codec,
    };
    use crate::ipc::ErrorCode;

    /// The error kind is read off the message, so the two shapes this
    /// module produces have to stay distinguishable.
    #[test]
    fn a_missing_tool_is_not_a_missing_sink() {
        assert_eq!(error_code_for("pactl not in PATH? (…)"), ErrorCode::Backend);
        assert_eq!(
            error_code_for("pactl [\"list\"] failed: connection refused"),
            ErrorCode::Backend
        );
        assert_eq!(
            error_code_for("no AirPods audio sink found — connect them first."),
            ErrorCode::Unavailable
        );
        // Whichever branch `nothing_to_act_on` takes, the kind follows.
        let message = nothing_to_act_on("audio sink");
        let want = if super::have_pactl() {
            ErrorCode::Unavailable
        } else {
            ErrorCode::Backend
        };
        assert_eq!(error_code_for(&message), want, "{message}");
    }

    /// A Bluetooth speaker and the AirPods, in that order — which is
    /// what made taking the first `bluez_output.*` send the volume,
    /// the profile and the ducking to the speaker.
    const SINKS: &str = "\
42\tbluez_output.AA_BB_CC_DD_EE_02.1\tPipeWire\ts16le 2ch 44100Hz\tRUNNING
43\tbluez_output.AA_BB_CC_DD_EE_01.1\tPipeWire\ts16le 2ch 44100Hz\tIDLE
44\talsa_output.pci-0000_00_1f.3.analog-stereo\tPipeWire\ts32le 2ch 48000Hz\tSUSPENDED";

    #[test]
    fn picks_the_sink_of_one_device() {
        let s = pick_sink(SINKS, "AA:BB:CC:DD:EE:01", None).expect("AirPods sink");
        assert_eq!(s.name, "bluez_output.AA_BB_CC_DD_EE_01.1");
        assert_eq!(s.id, 43);
        assert!(!s.is_default);
        assert!(pick_sink(SINKS, "11:22:33:44:55:66", None).is_none());
    }

    #[test]
    fn marks_the_default_sink() {
        let default = Some("bluez_output.AA_BB_CC_DD_EE_01.1");
        let s = pick_sink(SINKS, "AA:BB:CC:DD:EE:01", default).expect("AirPods sink");
        assert!(s.is_default);
        let other = pick_sink(SINKS, "AA:BB:CC:DD:EE:02", default).expect("speaker sink");
        assert!(!other.is_default);
    }

    /// The speaker is the one playing here; the ducking used to measure
    /// and lower whatever it found first.
    #[test]
    fn running_is_per_device() {
        let running = |addr| pick_sink(SINKS, addr, None).map(|s| s.running);
        assert_eq!(running("AA:BB:CC:DD:EE:02"), Some(true));
        assert_eq!(running("AA:BB:CC:DD:EE:01"), Some(false));
        assert_eq!(running("11:22:33:44:55:66"), None);
    }

    /// WirePlumber has named the sink `.a2dp-sink` and `.1` over the
    /// years; neither suffix may be matched on.
    #[test]
    fn suffix_does_not_matter() {
        let older = "7\tbluez_output.AA_BB_CC_DD_EE_01.a2dp-sink\tPipeWire\ts16le\tIDLE";
        let s = pick_sink(older, "AA:BB:CC:DD:EE:01", None).expect("AirPods sink");
        assert_eq!(s.id, 7);
    }

    const SINK_DETAIL: &str = "\
Sink #42
\tState: RUNNING
\tName: bluez_output.AA_BB_CC_DD_EE_02.1
\tDescription: Speaker
\tProperties:
\t\tapi.bluez5.codec = \"aac\"
\t\tapi.bluez5.profile = \"a2dp-sink\"
Sink #43
\tState: IDLE
\tName: bluez_output.AA_BB_CC_DD_EE_01.1
\tDescription: AirPods
\tProperties:
\t\tapi.bluez5.codec = \"sbc\"
\t\tapi.bluez5.profile = \"a2dp-sink\"";

    /// The plain `a2dp-sink` profile was read as AAC, and a PipeWire
    /// built without AAC runs SBC in it — `status` said "aac" over an
    /// SBC stream. The sink itself says which one it is.
    #[test]
    fn the_codec_comes_from_the_sink() {
        assert_eq!(
            parse_sink_codec(SINK_DETAIL, "AA:BB:CC:DD:EE:01").as_deref(),
            Some("sbc")
        );
        assert_eq!(
            parse_sink_codec(SINK_DETAIL, "AA:BB:CC:DD:EE:02").as_deref(),
            Some("aac")
        );
        assert!(parse_sink_codec(SINK_DETAIL, "11:22:33:44:55:66").is_none());
    }

    fn card(profiles: &[&str], codec: Option<&str>) -> CardInfo {
        CardInfo {
            name: "bluez_card.AA_BB_CC_DD_EE_01".into(),
            address: "AA:BB:CC:DD:EE:01".into(),
            active_profile: "a2dp-sink".into(),
            profiles: profiles.iter().map(|p| p.to_string()).collect(),
            codec: codec.map(|c| c.to_string()),
        }
    }

    /// `a2dp-sink` is not a codec of its own, so the list names what it
    /// runs instead of claiming AAC is on offer.
    #[test]
    fn available_codecs_are_the_real_ones() {
        let c = card(
            &["off", "a2dp-sink", "a2dp-sink-sbc_xq", "headset-head-unit"],
            Some("sbc"),
        );
        assert_eq!(available_codecs(&c), vec!["sbc", "sbc_xq"]);
        let with_aac = card(&["a2dp-sink", "a2dp-sink-aac"], Some("aac"));
        assert_eq!(available_codecs(&with_aac), vec!["aac"]);
    }

    #[test]
    fn asking_for_the_codec_already_running_is_no_error() {
        let c = card(&["off", "a2dp-sink", "a2dp-sink-sbc_xq"], Some("sbc"));
        set_codec(&c, "SBC").expect("already running sbc");
        let err = set_codec(&c, "aac").expect_err("no aac here").to_string();
        assert!(err.contains("not available"), "{err}");
    }

    // `pactl` replaced by a table: each call is recorded, and the
    // answers can be changed between calls.
    struct Fake {
        calls: std::cell::RefCell<Vec<String>>,
        fail: std::cell::Cell<bool>,
        volume: std::cell::Cell<u8>,
        sinks: std::cell::RefCell<String>,
    }

    const ADDR: &str = "AA:BB:CC:DD:EE:01";
    const SINK: &str =
        "7\tbluez_output.AA_BB_CC_DD_EE_01.1\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n";
    const CARD: &str = "Card #3\n\tName: bluez_card.AA_BB_CC_DD_EE_01\n\tActive Profile: a2dp-sink-aac\n\tProfiles:\n\t\ta2dp-sink-aac: A2DP (priority: 1)\n\t\toff: Off (priority: 0)\n";

    impl Fake {
        fn new(sinks: &str) -> Self {
            Self {
                calls: Default::default(),
                fail: Default::default(),
                volume: 50.into(),
                sinks: sinks.to_string().into(),
            }
        }

        fn run(&self, args: &[&str]) -> anyhow::Result<String> {
            self.calls.borrow_mut().push(args.join(" "));
            if self.fail.get() {
                anyhow::bail!("Connection failure");
            }
            Ok(match args {
                ["get-default-sink"] => "bluez_output.AA_BB_CC_DD_EE_01.1\n".into(),
                ["list", "sinks", "short"] => self.sinks.borrow().clone(),
                ["list", "cards"] => CARD.into(),
                ["get-sink-volume", _] => format!(
                    "Volume: front-left: 32768 /  {}% / -18.06 dB\n",
                    self.volume.get()
                ),
                ["get-sink-mute", _] => "Mute: no\n".into(),
                _ => String::new(),
            })
        }

        fn count(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    fn watched() -> super::Watched {
        let feed = std::sync::Arc::new(super::Feed::default());
        feed.alive.store(true, std::sync::atomic::Ordering::SeqCst);
        super::Watched {
            feed,
            last: std::sync::Mutex::new(None),
        }
    }

    fn at(w: &super::Watched, f: &Fake, t: std::time::Instant) -> crate::model::AudioState {
        w.reading_with(ADDR, t, &mut |a| f.run(a)).state
    }

    #[test]
    fn only_sink_card_and_server_events_count() {
        use super::relevant_event as r;
        assert!(r("Event 'change' on sink #7"));
        assert!(r("Event 'new' on card #3"));
        assert!(r("Event 'change' on server"));
        assert!(!r("Event 'new' on sink-input #12"));
        assert!(!r("Event 'change' on source #8"));
        assert!(!r("Event 'change' on client #40"));
        assert!(!r(""));
    }

    #[test]
    fn read_matches_what_pactl_says() {
        let f = Fake::new(SINK);
        let (r, clean) = super::read(ADDR, &mut |a| f.run(a));
        assert!(clean);
        assert_eq!(r.state.volume_percent, Some(50));
        assert!(r.state.is_default_sink && !r.state.muted);
        assert_eq!(r.state.codec.as_deref(), Some("aac"));
        // The sink and its running flag come out of the same read.
        let sink = r.sink.expect("a sink");
        assert_eq!(sink.id, 7);
        assert!(sink.running);
    }

    /// The media task used to ask `pactl` itself for this, once per
    /// poll, which is what the listener is there to avoid.
    #[test]
    fn the_sink_and_its_running_flag_come_from_the_cache() {
        let w = watched();
        let f = Fake::new(SINK);
        let t0 = std::time::Instant::now();
        let first = w.reading_with(ADDR, t0, &mut |a| f.run(a));
        assert!(first.sink.as_ref().is_some_and(|s| s.running));
        let reads = f.count();
        for i in 1..=5 {
            let again = w.reading_with(ADDR, t0 + std::time::Duration::from_secs(i), &mut |a| {
                f.run(a)
            });
            let sink = again.sink.expect("a sink");
            assert!(sink.running);
            assert_eq!(Some(sink.name), first.sink.clone().map(|s| s.name));
        }
        assert_eq!(f.count(), reads, "no pactl call for the sink alone");
        // An idle sink is reported as such, not as "no sink".
        *f.sinks.borrow_mut() =
            "7\tbluez_output.AA_BB_CC_DD_EE_01.1\tPipeWire\ts16le 2ch 48000Hz\tIDLE\n".into();
        w.feed.bump();
        let idle = w.reading_with(ADDR, t0 + std::time::Duration::from_secs(6), &mut |a| {
            f.run(a)
        });
        assert!(idle.sink.is_some_and(|s| !s.running));
    }

    /// Without a sink there is nothing to ask about, and a clean read
    /// that found none is still a clean read.
    #[test]
    fn an_absent_sink_is_not_an_idle_one() {
        let f = Fake::new("");
        let (r, clean) = super::read(ADDR, &mut |a| f.run(a));
        assert!(clean);
        assert!(r.sink.is_none());
    }

    #[test]
    fn a_quiet_server_is_not_asked_again() {
        let w = watched();
        let f = Fake::new(SINK);
        let t0 = std::time::Instant::now();
        let a = at(&w, &f, t0);
        let first = f.count();
        assert!(first > 0);
        for i in 1..=5 {
            let b = at(&w, &f, t0 + std::time::Duration::from_secs(3 * i));
            assert_eq!(a, b);
        }
        assert_eq!(f.count(), first, "no pactl call while nothing changes");
    }

    #[test]
    fn an_old_entry_another_pair_or_no_listener_read_again() {
        let t0 = std::time::Instant::now();
        let f = Fake::new(SINK);
        let w = watched();
        at(&w, &f, t0);
        let one = f.count();
        at(&w, &f, t0 + super::CACHE_MAX_AGE);
        assert_eq!(f.count(), 2 * one, "age");
        w.reading_with("11:22:33:44:55:66", t0, &mut |a| f.run(a));
        assert!(f.count() > 2 * one, "address");
    }

    #[test]
    fn without_a_listener_every_call_reads() {
        let f = Fake::new(SINK);
        let w = watched();
        w.feed
            .alive
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let t0 = std::time::Instant::now();
        at(&w, &f, t0);
        let one = f.count();
        at(&w, &f, t0);
        assert_eq!(f.count(), 2 * one);
    }

    #[test]
    fn a_failed_read_is_not_kept() {
        let w = watched();
        let f = Fake::new(SINK);
        let t0 = std::time::Instant::now();
        f.fail.set(true);
        let broken = at(&w, &f, t0);
        assert_eq!(broken, crate::model::AudioState::default());
        f.fail.set(false);
        let ok = at(&w, &f, t0 + std::time::Duration::from_secs(3));
        assert_eq!(ok.volume_percent, Some(50), "read again at the next poll");
        let after = f.count();
        at(&w, &f, t0 + std::time::Duration::from_secs(6));
        assert_eq!(f.count(), after, "and the good read is kept");
    }

    #[test]
    fn an_empty_list_and_a_sink_added_later() {
        let w = watched();
        let f = Fake::new("");
        let t0 = std::time::Instant::now();
        let none = at(&w, &f, t0);
        assert_eq!(none, crate::model::AudioState::default());
        let empty_reads = f.count();
        at(&w, &f, t0 + std::time::Duration::from_secs(3));
        assert_eq!(f.count(), empty_reads, "a clean empty read is kept");
        *f.sinks.borrow_mut() = SINK.into();
        w.feed.bump();
        let now = at(&w, &f, t0 + std::time::Duration::from_secs(6));
        assert_eq!(now.volume_percent, Some(50));
    }

    #[test]
    fn a_burst_of_events_costs_one_read() {
        let w = watched();
        let f = Fake::new(SINK);
        let t0 = std::time::Instant::now();
        at(&w, &f, t0);
        let one = f.count();
        for _ in 0..200 {
            w.feed.bump();
        }
        at(&w, &f, t0 + std::time::Duration::from_secs(3));
        assert_eq!(f.count(), 2 * one);
        at(&w, &f, t0 + std::time::Duration::from_secs(6));
        assert_eq!(f.count(), 2 * one);
    }

    fn sh(script: &str) -> impl FnMut() -> std::process::Command {
        let script = script.to_string();
        move || {
            let mut c = std::process::Command::new("sh");
            c.arg("-c").arg(&script);
            c
        }
    }

    fn until(what: &str, mut ok: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ok() {
            assert!(std::time::Instant::now() < end, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn ms(n: u64) -> std::time::Duration {
        std::time::Duration::from_millis(n)
    }

    #[test]
    fn the_listener_counts_events_and_is_killed_on_shutdown() {
        use std::sync::atomic::Ordering::SeqCst;
        let pidfile = std::env::temp_dir().join(format!("podctl-feed-{}", std::process::id()));
        let script = format!(
            "echo $$ > {}; printf \"Event 'change' on sink #1\\nEvent 'new' on sink-input #2\\n\\377\\nEvent 'change' on card #3\\n\"; exec sleep 60",
            pidfile.display()
        );
        let feed = std::sync::Arc::new(super::Feed::default());
        let f = std::sync::Arc::clone(&feed);
        let t = std::thread::spawn(move || f.follow(sh(&script), ms(10), ms(50), ms(5000)));
        // Start-up bump, then the sink and the card event; the
        // sink-input line and the byte that is not UTF-8 add nothing.
        until("two events", || feed.generation.load(SeqCst) == 3);
        assert!(feed.alive.load(SeqCst));
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        assert!(std::path::Path::new(&format!("/proc/{pid}")).exists());
        feed.shut_down();
        t.join().unwrap();
        assert!(!feed.alive.load(SeqCst));
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "the subscribe process is gone"
        );
        let _ = std::fs::remove_file(pidfile);
    }

    #[test]
    fn a_listener_that_dies_is_started_again_with_a_growing_wait() {
        use std::sync::atomic::Ordering::SeqCst;
        let log = std::env::temp_dir().join(format!("podctl-runs-{}", std::process::id()));
        let script = format!(
            "echo run >> {}; echo \"Event 'change' on server\"",
            log.display()
        );
        let feed = std::sync::Arc::new(super::Feed::default());
        let f = std::sync::Arc::clone(&feed);
        let t = std::thread::spawn(move || f.follow(sh(&script), ms(50), ms(200), ms(5000)));
        let runs = || std::fs::read_to_string(&log).map_or(0, |s| s.lines().count());
        until("a restart", || runs() >= 3);
        assert!(feed.generation.load(SeqCst) >= 4, "every start is an event");
        std::thread::sleep(ms(600));
        feed.shut_down();
        t.join().unwrap();
        // 50 ms flat would have been about 14 runs by now.
        assert!(runs() <= 8, "{} runs", runs());
        let _ = std::fs::remove_file(log);
    }

    #[test]
    fn polling_recovers_to_event_driven_snapshots() {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::sync::{Arc, Mutex, atomic::Ordering::SeqCst, mpsc};
        use std::time::{Duration, Instant};

        let w = super::Watched {
            feed: Arc::new(super::Feed::default()),
            last: Mutex::new(None),
        };
        let feed = Arc::clone(&w.feed);
        let (reader, mut events) = std::io::pipe().unwrap();
        // Keep the fake subscriber alive on this pipe so the test controls when the event arrives.
        let script = format!(
            r#"{{ IFS= read -r event && printf '%s\n' "$event"; IFS= read -r stop; }} < /proc/{}/fd/{}"#,
            std::process::id(),
            reader.as_raw_fd()
        );
        let (retry_ready, wait_for_retry) = mpsc::channel();
        let (allow_retry, retry_gate) = mpsc::channel();
        let listener = std::thread::spawn(move || {
            let _reader = reader;
            let mut first = true;
            let mut subscribe = sh(&script);
            feed.follow(
                || {
                    if std::mem::take(&mut first) {
                        return std::process::Command::new("/dev/null/pactl");
                    }
                    retry_ready.send(()).unwrap();
                    retry_gate.recv_timeout(Duration::from_secs(2)).unwrap();
                    subscribe()
                },
                ms(5),
                ms(10),
                ms(5000),
            );
        });

        wait_for_retry.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!w.feed.alive.load(SeqCst));
        assert_eq!(w.feed.generation.load(SeqCst), 0);
        let f = Fake::new(SINK);
        let t0 = Instant::now();
        let poll = |secs| at(&w, &f, t0 + Duration::from_secs(secs)).volume_percent;

        assert_eq!(poll(0), Some(50));
        let full_read = f.calls.take();
        assert_eq!(full_read.len(), 5);
        f.volume.set(40);
        assert_eq!(poll(3), Some(40));
        assert_eq!(f.calls.take(), full_read);

        f.volume.set(60);
        allow_retry.send(()).unwrap();
        until("the subscriber is ready", || w.feed.alive.load(SeqCst));
        assert_eq!(w.feed.generation.load(SeqCst), 1);
        assert_eq!(poll(6), Some(60));
        assert_eq!(f.calls.take(), full_read);
        assert_eq!(poll(9), Some(60));
        assert_eq!(f.count(), 0);

        f.volume.set(70);
        writeln!(events, "Event 'change' on sink #7").unwrap();
        until("the sink event arrives", || {
            w.feed.generation.load(SeqCst) == 2
        });
        assert_eq!(poll(12), Some(70));
        assert_eq!(f.calls.take(), full_read);

        // A change with no event stays cached until 30 seconds after the last full read.
        f.volume.set(80);
        assert_eq!(poll(41), Some(70));
        assert_eq!(f.count(), 0);
        assert_eq!(poll(42), Some(80));
        assert_eq!(f.calls.take(), full_read);

        drop(w);
        listener.join().unwrap();
    }

    #[test]
    fn a_missing_pactl_leaves_the_listener_down_and_reads_polling() {
        use std::sync::atomic::Ordering::SeqCst;
        let feed = std::sync::Arc::new(super::Feed::default());
        let f = std::sync::Arc::clone(&feed);
        let t = std::thread::spawn(move || {
            f.follow(
                || std::process::Command::new("podctl-no-such-pactl"),
                ms(10),
                ms(20),
                ms(5000),
            )
        });
        std::thread::sleep(ms(100));
        assert!(!feed.alive.load(SeqCst));
        assert_eq!(feed.generation.load(SeqCst), 0);
        feed.shut_down();
        t.join().unwrap();
    }
}
