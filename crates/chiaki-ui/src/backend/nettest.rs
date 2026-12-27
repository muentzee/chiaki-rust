//! Connection test: measures latency, packet loss and bandwidth between this
//! PC and a console, then recommends stream settings.
//!
//! Loss is measured on real streams, one short session per bitrate, because
//! only the console's own video traffic shows what a stream will do. The
//! sessions decode nothing. The bandwidth estimate (packet bursts) comes last
//! in a session of its own: it relies on undocumented console behaviour, and
//! the other results must survive if it fails.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chiaki_core::senkusha::{LinkProbe, LinkProbeResult};
use chiaki_core::session::{
    quit_reason_string, ConnectInfo, QuitReason, Session, SessionCallbacks, SessionEvent, VideoFrame,
};
use chiaki_settings::settings::{FpsPreset, ResolutionPreset, Settings};
use chiaki_settings::Codec;

use super::events::{UiEvent, UiEventSender};

/// Requested bitrates, highest first; the first clean one ends the search.
const STAGES_KBPS: [u32; 4] = [100_000, 50_000, 30_000, 15_000];
/// Recommended bitrates are rounded down to one of these.
const TIERS_KBPS: [u32; 9] =
    [100_000, 80_000, 60_000, 50_000, 40_000, 30_000, 20_000, 15_000, 10_000];
/// Skipped after the first frame, until the console's encoder has settled.
const WARM_UP: Duration = Duration::from_secs(2);
const MEASURE: Duration = Duration::from_secs(8);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
/// The console needs a moment before it accepts the next session.
const PAUSE: Duration = Duration::from_secs(2);
const IN_USE_RETRIES: usize = 4;
/// Loss the error correction hides well (percent of video packets).
const CLEAN_LOSS_PERCENT: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stage {
    pub requested_kbps: u32,
    /// Highest one-second bitrate that really arrived.
    pub peak_kbps: u32,
    pub received: u64,
    pub lost: u64,
    pub frames: u64,
    /// Frames error correction could not save.
    pub frames_lost: u64,
}

impl Stage {
    pub fn loss_percent(&self) -> f64 {
        let total = self.received + self.lost;
        if total == 0 { 0.0 } else { self.lost as f64 * 100.0 / total as f64 }
    }

    pub fn clean(&self) -> bool {
        self.frames > 0 && self.frames_lost == 0 && self.loss_percent() <= CLEAN_LOSS_PERCENT
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Latency {
    pub avg_ms: f64,
    pub min_ms: f64,
    /// 95 % of the pings were at least this fast.
    pub p95_ms: f64,
    pub lost: u32,
    pub sent: u32,
}

impl Latency {
    fn from_probe(probe: &LinkProbeResult) -> Option<Self> {
        let mut ms: Vec<f64> = probe.rtt_us.iter().map(|us| *us as f64 / 1000.0).collect();
        ms.sort_by(f64::total_cmp);
        let n = ms.len();
        Some(Self {
            avg_ms: ms.iter().sum::<f64>() / n as f64,
            min_ms: *ms.first()?,
            p95_ms: ms[(n * 95).div_ceil(100) - 1],
            lost: probe.pings_lost,
            sent: probe.pings_lost + n as u32,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Recommendation {
    pub bitrate_kbps: u32,
    /// 1080p, or 720p if even the lowest stage was not clean.
    pub full_hd: bool,
    pub note: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub ps5: bool,
    pub latency: Option<Latency>,
    pub stages: Vec<Stage>,
    pub burst_kbps: Option<u64>,
    pub recommendation: Recommendation,
}

fn tier_at_most(kbps: u64) -> u32 {
    TIERS_KBPS.into_iter().find(|t| u64::from(*t) <= kbps).unwrap_or(10_000)
}

fn recommend(stages: &[Stage], burst_kbps: Option<u64>) -> Recommendation {
    let Some(clean) = stages.iter().find(|s| s.clean()) else {
        return Recommendation {
            bitrate_kbps: 10_000,
            full_hd: false,
            note: "連最低一檔也有丟包。先把 PS5 接上網線，電腦靠近路由器或也接網線，再測一次。".into(),
        };
    };
    let requested = u64::from(clean.requested_kbps);
    let peak = u64::from(clean.peak_kbps);
    // A quiet picture needs few bits: a clean run then proves little.
    let proven = peak * 10 >= requested * 6;
    let limit = match burst_kbps {
        _ if proven => requested,
        // Half the capacity stays free for bursts and other traffic.
        Some(burst) => requested.min((burst / 2).max(peak)),
        None => requested.min((peak * 3 / 2).max(30_000)),
    };
    let bitrate_kbps = tier_at_most(limit);
    let note = if !proven {
        format!(
            "測試時畫面太靜，主機實際只送到 {:.0} Mbps，所以這個推薦偏保守。先在 PS5 開著遊戲、停在有動態的畫面，再測一次會更準。",
            peak as f64 / 1000.0
        )
    } else if stages.len() > 1 {
        "更高的碼率會丟包，這一檔乾淨。想再往上，先改善網絡（網線優先）。".into()
    } else {
        "這個碼率下連線乾淨。".into()
    };
    Recommendation { bitrate_kbps, full_hd: true, note }
}

/// Writes the recommendation into the LAN settings.
pub fn apply(report: &Report, s: &mut Settings) {
    let r = &report.recommendation;
    let resolution = if r.full_hd { ResolutionPreset::P1080 } else { ResolutionPreset::P720 };
    if report.ps5 {
        s.set_resolution_local_ps5(resolution);
        s.set_fps_local_ps5(FpsPreset::Fps60);
        s.set_bitrate_local_ps5(u64::from(r.bitrate_kbps));
        if s.codec_local_ps5() == Codec::H264 {
            s.set_codec_local_ps5(Codec::H265);
        }
    } else {
        // Only the PS4 Pro streams 1080p: keep the user's resolution.
        s.set_fps_local_ps4(FpsPreset::Fps60);
        s.set_bitrate_local_ps4(u64::from(r.bitrate_kbps));
    }
}

// ---------------------------------------------------------------------------
// State shared with the UI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub enum NetTestState {
    #[default]
    Idle,
    Running(String),
    Done(Report),
    Failed(String),
}

#[derive(Clone)]
pub struct NetTestHandle {
    state: Arc<Mutex<NetTestState>>,
    cancel: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    events: UiEventSender,
}

impl NetTestHandle {
    pub fn new(events: UiEventSender) -> Self {
        Self {
            state: Arc::default(),
            cancel: Arc::default(),
            running: Arc::default(),
            events,
        }
    }

    /// Layout check without a console (`CHIAKI_UI_FAKE_NETTEST=1`).
    pub fn show_sample(&self) {
        let stage = |requested_kbps, peak_kbps, lost, frames_lost| Stage {
            requested_kbps, peak_kbps, received: 60_000, lost, frames: 480, frames_lost,
        };
        let stages = vec![stage(100_000, 93_400, 840, 11), stage(50_000, 49_100, 12, 0)];
        let recommendation = recommend(&stages, Some(287_000));
        self.set(NetTestState::Done(Report {
            ps5: true,
            latency: Some(Latency { avg_ms: 3.4, min_ms: 1.9, p95_ms: 8.7, lost: 1, sent: 100 }),
            stages,
            burst_kbps: Some(287_000),
            recommendation,
        }));
    }

    pub fn state(&self) -> NetTestState {
        lock(&self.state).clone()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Cancels a running test and waits until the console is free again.
    pub fn cancel_and_wait(&self, timeout: Duration) {
        self.cancel();
        let started = Instant::now();
        while self.is_running() && started.elapsed() < timeout {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn set(&self, state: NetTestState) {
        *lock(&self.state) = state;
        self.events.send(UiEvent::NetTest);
    }

    /// Runs the test on its own thread. `prepare` wakes the console and
    /// returns the connection data of one session. Does nothing if a test is
    /// already running.
    pub fn start(
        &self,
        ps5: bool,
        prepare: impl FnOnce() + Send + 'static,
        connect_info: impl Fn(u32) -> Result<ConnectInfo, String> + Send + 'static,
    ) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancel.store(false, Ordering::SeqCst);
        self.set(NetTestState::Running("正在連接主機…".into()));
        let this = self.clone();
        let spawned = std::thread::Builder::new().name("chiaki-ui-nettest".into()).spawn(move || {
            prepare();
            let mut run = |kbps: u32, probe: LinkProbe| {
                run_with_retry(&this.cancel, || {
                    let info = connect_info(kbps).map_err(StageError::Failed)?;
                    run_session(info, kbps, probe, &this.cancel)
                })
            };
            let result = run_test(ps5, &this.cancel, &mut run, &|text| {
                this.set(NetTestState::Running(text));
            });
            tracing::info!("Connection test: {result:?}");
            this.running.store(false, Ordering::SeqCst);
            this.set(match result {
                Ok(report) => NetTestState::Done(report),
                Err(StageError::Canceled) => NetTestState::Idle,
                Err(StageError::InUse) => {
                    NetTestState::Failed("PS5 的 Remote Play 正被佔用。先中斷其他串流，再試一次。".into())
                }
                Err(StageError::Failed(text)) => NetTestState::Failed(text),
            });
        });
        if let Err(err) = spawned {
            self.running.store(false, Ordering::SeqCst);
            self.set(NetTestState::Failed(format!("無法開始測試：{err}")));
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------------------
// Test sequence
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum StageError {
    Canceled,
    /// The console still holds the previous session.
    InUse,
    Failed(String),
}

type StageOutcome = Result<(Option<Stage>, LinkProbeResult), StageError>;

fn run_test(
    ps5: bool,
    cancel: &AtomicBool,
    run: &mut dyn FnMut(u32, LinkProbe) -> StageOutcome,
    progress: &dyn Fn(String),
) -> Result<Report, StageError> {
    let mut latency = None;
    let mut stages = Vec::new();
    for (i, kbps) in STAGES_KBPS.into_iter().enumerate() {
        progress(format!("第 {} 步：以 {} Mbps 試跑，量延遲和丟包…", i + 1, kbps / 1000));
        let pings = if i == 0 { 100 } else { 0 };
        let (stage, probe) = run(kbps, LinkProbe { pings, ..Default::default() })?;
        if i == 0 {
            latency = Latency::from_probe(&probe);
        }
        let stage = stage.ok_or_else(|| StageError::Failed("主機沒有送出畫面。".into()))?;
        stages.push(stage);
        if stage.clean() {
            break;
        }
    }
    progress("最後一步：估算帶寬…".into());
    let probe = LinkProbe { burst: true, calibrate_only: true, ..Default::default() };
    let burst_kbps = match run(STAGES_KBPS[0], probe) {
        Ok((_, probe)) => probe.burst_kbps,
        Err(StageError::Canceled) => return Err(StageError::Canceled),
        Err(err) => {
            tracing::warn!("Bandwidth estimate failed: {err:?}");
            None
        }
    };
    if cancel.load(Ordering::SeqCst) {
        return Err(StageError::Canceled);
    }
    let recommendation = recommend(&stages, burst_kbps);
    Ok(Report { ps5, latency, stages, burst_kbps, recommendation })
}

fn run_with_retry(cancel: &AtomicBool, mut run: impl FnMut() -> StageOutcome) -> StageOutcome {
    let mut result = run();
    for _ in 0..IN_USE_RETRIES {
        if result != Err(StageError::InUse) {
            break;
        }
        pause(cancel, PAUSE)?;
        result = run();
    }
    if result.is_ok() {
        pause(cancel, PAUSE)?;
    }
    result
}

fn pause(cancel: &AtomicBool, time: Duration) -> Result<(), StageError> {
    let started = Instant::now();
    while started.elapsed() < time {
        if cancel.load(Ordering::SeqCst) {
            return Err(StageError::Canceled);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[derive(Default)]
struct Counters {
    bytes: AtomicU64,
    frames: AtomicU64,
    frames_lost: AtomicU64,
    pin: AtomicBool,
    quit: Mutex<Option<(QuitReason, String)>>,
}

impl SessionCallbacks for Counters {
    fn video_frame(&self, frame: VideoFrame<'_>) -> bool {
        self.bytes.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        self.frames.fetch_add(1, Ordering::Relaxed);
        self.frames_lost.fetch_add(frame.frames_lost.max(0) as u64, Ordering::Relaxed);
        true
    }

    fn event(&self, ev: SessionEvent) {
        match ev {
            SessionEvent::LoginPinRequest(_) => self.pin.store(true, Ordering::SeqCst),
            SessionEvent::Quit { reason, reason_str } => {
                *lock(&self.quit) = Some((reason, reason_str));
            }
            _ => {}
        }
    }
}

fn run_session(info: ConnectInfo, kbps: u32, probe: LinkProbe, cancel: &AtomicBool) -> StageOutcome {
    let counters = Arc::new(Counters::default());
    let mut session = Session::new(info, counters.clone())
        .map_err(|err| StageError::Failed(format!("無法連接主機：{err}")))?;
    session.set_link_probe(probe);
    session
        .start()
        .map_err(|err| StageError::Failed(format!("無法連接主機：{err}")))?;
    let result = measure(&session, &counters, kbps, probe, cancel);
    session.stop();
    session.fini();
    result.map(|stage| (stage, session.link_probe_result().unwrap_or_default()))
}

fn measure(
    session: &Session,
    counters: &Counters,
    requested_kbps: u32,
    probe: LinkProbe,
    cancel: &AtomicBool,
) -> Result<Option<Stage>, StageError> {
    let check = || {
        if cancel.load(Ordering::SeqCst) {
            return Err(StageError::Canceled);
        }
        if counters.pin.load(Ordering::SeqCst) {
            return Err(StageError::Failed("這台 PS5 要輸入登入 PIN，請先在主機上登入再測試。".into()));
        }
        match &*lock(&counters.quit) {
            None => Ok(()),
            Some((QuitReason::SessionRequestRpInUse, _)) => Err(StageError::InUse),
            Some((reason, _)) => Err(StageError::Failed(format!(
                "連線中斷（{}）。確認 PS5 已開機、和電腦在同一個網絡。",
                quit_reason_string(*reason)
            ))),
        }
    };
    let tick = || std::thread::sleep(Duration::from_millis(20));

    let started = Instant::now();
    // The codec header arrives as a first "frame", hence 1.
    while counters.frames.load(Ordering::Relaxed) <= 1 {
        if probe.calibrate_only && matches!(&*lock(&counters.quit), Some((QuitReason::Stopped, _))) {
            return Ok(None);
        }
        check()?;
        if started.elapsed() > CONNECT_TIMEOUT {
            return Err(StageError::Failed("等不到主機的畫面，請確認 PS5 已開機。".into()));
        }
        tick();
    }
    let started = Instant::now();
    while started.elapsed() < WARM_UP {
        check()?;
        tick();
    }

    let read = || {
        let (received, lost) = session.video_packet_totals();
        (
            received,
            lost,
            counters.frames.load(Ordering::Relaxed),
            counters.frames_lost.load(Ordering::Relaxed),
        )
    };
    let first = read();
    let started = Instant::now();
    let mut peak_kbps = 0;
    let (mut second, mut second_bytes) = (started, counters.bytes.load(Ordering::Relaxed));
    while started.elapsed() < MEASURE {
        check()?;
        tick();
        let span = second.elapsed();
        if span >= Duration::from_secs(1) {
            let bytes = counters.bytes.load(Ordering::Relaxed);
            let kbps = (bytes - second_bytes) as f64 * 8.0 / 1000.0 / span.as_secs_f64();
            peak_kbps = peak_kbps.max(kbps as u32);
            (second, second_bytes) = (Instant::now(), bytes);
        }
    }
    let last = read();
    Ok(Some(Stage {
        requested_kbps,
        peak_kbps,
        received: last.0 - first.0,
        lost: last.1 - first.1,
        frames: last.2 - first.2,
        frames_lost: last.3 - first.3,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(requested: u32, peak: u32, lost: u64, frames_lost: u64) -> Stage {
        Stage {
            requested_kbps: requested,
            peak_kbps: peak,
            received: 10_000,
            lost,
            frames: 480,
            frames_lost,
        }
    }

    #[test]
    fn clean_100_is_recommended() {
        let r = recommend(&[stage(100_000, 92_000, 0, 0)], None);
        assert_eq!((r.bitrate_kbps, r.full_hd), (100_000, true));
    }

    #[test]
    fn quiet_picture_does_not_prove_100() {
        let quiet = [stage(100_000, 8_000, 0, 0)];
        assert_eq!(recommend(&quiet, None).bitrate_kbps, 30_000);
        // 300 Mbit/s measured: 100 fits; 90 Mbit/s: only 40 does.
        assert_eq!(recommend(&quiet, Some(300_000)).bitrate_kbps, 100_000);
        assert_eq!(recommend(&quiet, Some(90_000)).bitrate_kbps, 40_000);
        assert!(recommend(&quiet, Some(300_000)).note.contains("8 Mbps"));
    }

    #[test]
    fn loss_steps_down_and_gives_up_at_720p() {
        let r = recommend(&[stage(100_000, 90_000, 300, 9), stage(50_000, 48_000, 2, 0)], None);
        assert_eq!((r.bitrate_kbps, r.full_hd), (50_000, true));
        let all_bad = STAGES_KBPS.map(|k| stage(k, k, 900, 20));
        let r = recommend(&all_bad, Some(500_000));
        assert_eq!((r.bitrate_kbps, r.full_hd), (10_000, false));
    }

    #[test]
    fn a_lost_frame_is_never_clean() {
        assert!(stage(100_000, 90_000, 40, 0).clean());
        assert!(!stage(100_000, 90_000, 0, 1).clean());
        assert!(!stage(100_000, 90_000, 100, 0).clean());
        assert!(!Stage { frames: 0, ..stage(100_000, 0, 0, 0) }.clean());
    }

    #[test]
    fn latency_from_pings() {
        let probe = LinkProbeResult {
            rtt_us: (1..=100).map(|i| i * 100).collect(),
            pings_lost: 3,
            burst_kbps: None,
        };
        let l = Latency::from_probe(&probe).unwrap();
        assert_eq!((l.min_ms, l.p95_ms, l.lost, l.sent), (0.1, 9.5, 3, 103));
        assert!((l.avg_ms - 5.05).abs() < 1e-9);
        assert_eq!(Latency::from_probe(&LinkProbeResult::default()), None);
    }

    #[test]
    fn sequence_stops_at_first_clean_stage() {
        let calls = Mutex::new(Vec::new());
        let mut run = |kbps: u32, probe: LinkProbe| {
            lock(&calls).push((kbps, probe.pings, probe.burst));
            if probe.calibrate_only {
                // A failing bandwidth estimate must not cost the report.
                return Err(StageError::Failed("no".into()));
            }
            let lost = if kbps > 50_000 { 5 } else { 0 };
            let probe = LinkProbeResult { rtt_us: vec![2_000], ..Default::default() };
            Ok((Some(stage(kbps, kbps, 0, lost)), probe))
        };
        let report = run_test(true, &AtomicBool::new(false), &mut run, &|_| {}).unwrap();
        assert_eq!(
            *lock(&calls),
            [(100_000, 100, false), (50_000, 0, false), (100_000, 0, true)]
        );
        assert_eq!(report.recommendation.bitrate_kbps, 50_000);
        assert_eq!(report.latency.unwrap().avg_ms, 2.0);
    }

    #[test]
    fn busy_console_is_retried_and_cancel_wins() {
        let cancel = AtomicBool::new(false);
        let mut tries = 0;
        let result = run_with_retry(&cancel, || {
            tries += 1;
            if tries == 1 { Err(StageError::InUse) } else { Err(StageError::Failed("x".into())) }
        });
        assert_eq!((tries, result), (2, Err(StageError::Failed("x".into()))));
        cancel.store(true, Ordering::SeqCst);
        assert_eq!(run_with_retry(&cancel, || Err(StageError::InUse)), Err(StageError::Canceled));
    }

    /// Nobody listens on loopback: the test must end with a message and leave
    /// the handle free for the next run.
    #[test]
    fn unreachable_console_reports_failure() {
        let queue = super::super::UiEventQueue::new();
        let handle = NetTestHandle::new(queue.sender());
        let settings = super::super::tests::test_settings();
        let req = super::super::ConnectRequest::from_address(
            "127.0.0.1".into(),
            true,
            super::super::LinkQuality::Local,
        );
        handle.start(true, || {}, move |_| {
            super::super::sessions::build_connect_info(&req, &settings).map_err(|e| e.to_string())
        });
        let started = Instant::now();
        while handle.is_running() && started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(matches!(handle.state(), NetTestState::Failed(_)), "{:?}", handle.state());
    }

    #[test]
    fn apply_writes_lan_settings_only() {
        let mut s = super::super::tests::test_settings();
        s.set_codec_local_ps5(Codec::H265Hdr);
        let remote = s.bitrate_remote_ps5();
        let recommendation = recommend(&[stage(50_000, 48_000, 0, 0)], None);
        let report = Report { ps5: true, latency: None, stages: vec![], burst_kbps: None, recommendation };
        apply(&report, &mut s);
        assert_eq!(s.bitrate_local_ps5(), 50_000);
        assert_eq!(s.resolution_local_ps5(), ResolutionPreset::P1080);
        assert_eq!(s.codec_local_ps5(), Codec::H265Hdr, "HDR choice is kept");
        assert_eq!(s.bitrate_remote_ps5(), remote);
    }
}
