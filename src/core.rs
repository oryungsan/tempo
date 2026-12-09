//! 앱 상태 한곳 — 데이터 · 타이머 실행 상태 · 알람 스케줄 · 울리는 중 목록. UI/단축키/API/트레이가 모두 이걸 공유.
use crate::alarm;
use crate::audio::{self, PlayOpts};
use crate::engine::{unix_now, Cmd, Engine, Event, Opts, Phase};
use crate::model::{AlarmDef, Data, Id, Reminder, Repeat, TimerDef};
use crate::store::{self, log};
use chrono::{DateTime, Local, TimeZone};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct TimerView {
    pub id: Id,
    pub name: String,
    pub color: String,
    pub phase: Phase,
    pub idx: usize,
    pub n: usize,
    pub step_name: String,
    pub next_name: Option<String>,
    pub step_rem: Duration,
    pub total_rem: Duration,
    pub total: Duration,
    pub frac: f32,
    pub step_secs: Vec<u32>,
    pub chain_start_unix: i64,
    /// 반복 회차 (0 = 첫 회)
    pub loops: u32,
    /// 단계마다 멈춤 — 다음 단계 시작 대기 중
    pub waiting: bool,
    pub epoch: u64,
    /// 끝난 지 얼마 (끝 상태일 때)
    pub done_for: Option<Duration>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RingKind {
    Alarm(Id),
    Timer(Id),
    Reminder(Id),
    Countdown(Id),
    Dday(Id),
}

pub struct Ring {
    pub kind: RingKind,
    pub title: String,
    pub subtitle: String,
    pub at: DateTime<Local>,
    since: Instant,
    stop: Arc<AtomicBool>,
}

/// 하루 기록 (타이머별): 완료 횟수 · 진행한 시간 · 포모도로 집중 횟수/시간
#[derive(Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct DayStat {
    pub completes: u32,
    pub secs: u32,
    pub focus_count: u32,
    pub focus_secs: u32,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Stats {
    /// "YYYY-MM-DD" → 타이머 id(문자열) → 기록
    days: std::collections::BTreeMap<String, HashMap<String, DayStat>>,
}

fn stats_path() -> std::path::PathBuf {
    store::dir().join("stats.json")
}

#[derive(Default)]
struct AlarmRt {
    next: Option<DateTime<Local>>,
    snooze: Option<DateTime<Local>>,
    /// 이 PC 에서 마지막으로 울린 시각 (연동: 다른 PC 가 먼저 울리고 끈 일회성 알람 판단)
    rang: Option<DateTime<Local>>,
    /// `next` 를 계산할 때의 알람 시각 · 요일 · 켬 — 이게 바뀐 알람만 다시 계산 (껐다 켜면 다시 계산)
    sig: Option<AlarmSig>,
}

type AlarmSig = (u32, u32, [bool; 7], bool);

fn alarm_sig(a: &AlarmDef) -> AlarmSig {
    (a.hour, a.minute, a.days, a.enabled)
}

/// 업데이트 넘기기 파일 — 옛 프로세스가 쓰고 새(또는 되돌린) 프로세스가 읽음
pub fn handover_path() -> std::path::PathBuf {
    store::dir().join("update-runs.json")
}

/// 이 프로세스가 어떻게 켜졌나 (넘기기 파일 처리)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handover {
    /// 보통 실행
    Normal,
    /// --after-update: 업데이트로 새로 켜짐
    AfterUpdate,
    /// --after-rollback: 새 버전이 망가져 옛 버전으로 되돌려 켜짐
    AfterRollback,
}

pub struct Core {
    data: Mutex<Data>,
    rt: Mutex<HashMap<Id, Engine>>,
    alarm_rt: Mutex<HashMap<Id, AlarmRt>>,
    rings: Mutex<Vec<Ring>>,
    ctx: OnceLock<eframe::egui::Context>,
    preview: Mutex<Option<Arc<AtomicBool>>>,
    pub hotkey_tid: AtomicU32,
    /// 등록 실패한 단축키 (다른 프로그램이 사용 중)
    pub hotkey_busy: Mutex<HashSet<String>>,
    pub open_main: AtomicBool,
    pub quit: AtomicBool,
    /// 카드 메뉴 「편집」 → 메인 창에서 그 타이머 편집기 열기
    pub edit_request: Mutex<Option<Id>>,
    /// 카드 두 번 누름 → 메인 창에서 그 타이머 집중 화면
    pub focus_request: Mutex<Option<Id>>,
    /// 카운트다운 · 디데이 카드에서 → 메인 창에서 편집 (true = 디데이)
    pub clock_request: Mutex<Option<(bool, Id)>>,
    /// 자동 업데이트 상태 (설정 화면 표시용)
    pub update_state: Mutex<crate::update::UpdateState>,
    /// 화면 쪽이 바쁨 (편집 창 열림 · 스톱워치) — 업데이트 미룸
    pub ui_hold: AtomicBool,
    /// 업데이트 교체 중 — 진행 상태를 저장한 뒤 바뀐 것은 새 버전에 안 넘어가므로 상태 변경을 받지 않음
    frozen: AtomicBool,
    /// 이번 실행이 이어받은 넘기기 (예정 수, 이어받은 수) — /api/update 로 감시에게
    pub handover: Mutex<Option<(usize, usize)>>,
    /// 메인 창이 열려 있음 — 업데이트 후 다시 열기
    pub main_visible: AtomicBool,
    /// 끝나기 전 화면 효과 미리 보기 (타이머, 시작, 효과들)
    pub fx_preview: Mutex<Option<(Id, Instant, Vec<crate::model::WarnFx>)>>,
    /// 디데이 「다시 알림」 — id → (울릴 시각, 알림 문구)
    dday_snooze: Mutex<HashMap<Id, (chrono::NaiveDateTime, String)>>,
    stats: Mutex<Stats>,
    /// 닫은 카드 (그 타이머를 다시 시작하면 다시 보임)
    hidden_cards: Mutex<std::collections::HashSet<Id>>,
    /// 직접 연 카드 (카드 설정이 「끄기」거나 대기 중이어도 보임, 닫을 때까지)
    opened_cards: Mutex<std::collections::HashSet<Id>>,
    /// 리마인더별로 이미 울린 due (같은 시각에 두 번 안 울리게)
    rem_fired: Mutex<HashMap<Id, String>>,
    /// To Do 연동 상태 (설정 화면 표시용)
    pub todo: Mutex<crate::todo::TodoState>,
    /// 성능 측정 (/api/debug?bench=1): 끝 시각 · 프레임 간격(ms) · update 시간(ms)
    pub bench_until: Mutex<Option<Instant>>,
    pub frame_ms: Mutex<Vec<f32>>,
    pub update_ms: Mutex<Vec<f32>>,
    pub work_area: (f32, f32, f32, f32),
    /// 모든 모니터를 합친 범위 (논리 좌표, 왼·위·오·아래)
    pub virtual_screen: (f32, f32, f32, f32),
}

impl Core {
    pub fn new(data: Data, work_area: (f32, f32, f32, f32), virtual_screen: (f32, f32, f32, f32)) -> Self {
        let c = Core {
            data: Mutex::new(data),
            rt: Mutex::new(HashMap::new()),
            alarm_rt: Mutex::new(HashMap::new()),
            rings: Mutex::new(Vec::new()),
            ctx: OnceLock::new(),
            preview: Mutex::new(None),
            hotkey_tid: AtomicU32::new(0),
            hotkey_busy: Mutex::new(HashSet::new()),
            open_main: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            edit_request: Mutex::new(None),
            focus_request: Mutex::new(None),
            clock_request: Mutex::new(None),
            dday_snooze: Mutex::new(HashMap::new()),
            fx_preview: Mutex::new(None),
            update_state: Mutex::new(Default::default()),
            ui_hold: AtomicBool::new(false),
            frozen: AtomicBool::new(false),
            handover: Mutex::new(None),
            main_visible: AtomicBool::new(false),
            rem_fired: Mutex::new(HashMap::new()),
            hidden_cards: Mutex::new(HashSet::new()),
            opened_cards: Mutex::new(HashSet::new()),
            todo: Mutex::new(Default::default()),
            stats: Mutex::new(std::fs::read_to_string(stats_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()),
            bench_until: Mutex::new(None),
            frame_ms: Mutex::new(Vec::new()),
            update_ms: Mutex::new(Vec::new()),
            work_area,
            virtual_screen,
        };
        c.sync_runtime();
        c
    }

    /// 저장된 창 위치가 지금 화면들 안에 (제목 줄이 보일 만큼) 있나 — 모니터를 뺐거나 해상도가 바뀐 경우 대비
    pub fn on_screen(&self, x: f32, y: f32) -> bool {
        let (l, t, r, b) = self.virtual_screen;
        x >= l - 40.0 && y >= t - 10.0 && x + 80.0 <= r && y + 40.0 <= b
    }

    pub fn set_ctx(&self, ctx: eframe::egui::Context) {
        let _ = self.ctx.set(ctx);
    }

    pub fn repaint(&self) {
        if let Some(c) = self.ctx.get() {
            c.request_repaint();
        }
    }

    // ── 데이터 ─────────────────────────────────────────────

    /// 업데이트 교체 시작 · 실패로 풀기 (update.rs 만)
    /// 받은 다른 PC 변경 처리와 같은 잠금 안에서 바꿈 — 처리 도중 상태가 바뀌어 보류 큐에 늦게 남거나,
    /// 보류분 재적용과 새 수신이 엇갈리지 않게. 풀면(교체 취소) 그사이 보류한 변경을 이어서 적용
    pub fn freeze(&self, on: bool) {
        crate::sync::switch_freeze(self, on, || {
            self.frozen.store(on, Ordering::SeqCst);
            if on {
                log("update: freezing changes for handover");
            }
        });
    }

    /// 교체 중이면 true + 기록 (그 변경은 버림 — PC 연동 변경은 다시 연결할 때 상대가 다시 보냄)
    fn refuse(&self, what: &str) -> bool {
        let f = self.frozen.load(Ordering::SeqCst);
        if f {
            log(format!("update in progress — ignored {what}"));
        }
        f
    }

    pub fn data(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 데이터 바꾸기 → 저장 · 실행 상태 맞추기 · 단축키 다시 등록
    pub fn update(&self, f: impl FnOnce(&mut Data)) {
        if self.refuse("change") {
            return;
        }
        self.update_inner(f);
    }

    /// 앱이 스스로 바꾸는 상태(울린 일회성 알람 끄기 · 카운트다운/디데이 「울렸음」) — 업데이트 교체 중에도 막지 않음.
    /// 막으면 교체가 취소됐을 때 그 알람이 꺼지지 않고 다음 날 또 울림. 저장은 바로 되므로 교체가 이어져도 새 버전이 읽음
    fn update_internal(&self, f: impl FnOnce(&mut Data)) {
        if self.frozen.load(Ordering::SeqCst) {
            log("update in progress — internal state change applied anyway");
        }
        self.update_inner(f);
    }

    fn update_inner(&self, f: impl FnOnce(&mut Data)) {
        let hk_before = self.hotkey_sig();
        let (before, after) = {
            let mut d = self.data();
            let before = crate::sync::items(&d);
            f(&mut d);
            store::save(&d);
            (before, crate::sync::items(&d))
        };
        crate::sync::local_diff(&before, &after);
        self.sync_runtime();
        if self.hotkey_sig() != hk_before {
            self.reload_hotkeys();
        }
        self.repaint();
    }

    /// 창 위치처럼 자주 바뀌는 값 — 저장만
    pub fn update_quiet(&self, f: impl FnOnce(&mut Data)) {
        if self.refuse("quiet change") {
            return;
        }
        let (before, after) = {
            let mut d = self.data();
            let before = crate::sync::items(&d);
            f(&mut d);
            store::save(&d);
            (before, crate::sync::items(&d))
        };
        crate::sync::local_diff(&before, &after);
    }

    // ── PC 연동 ───────────────────────────────────────────

    /// 연동용 실행 상태
    pub fn run_snap(&self, id: Id) -> Option<crate::engine::Snap> {
        self.rt.lock().unwrap().get(&id).map(|e| e.snapshot(Instant::now(), crate::sync::now_ms()))
    }

    /// 업데이트 직전: 모든 타이머 진행 상태 저장 (새 버전이 이어받음).
    /// 임시 파일에 쓰고 다시 읽어 확인한 뒤 이름 바꾸기 — 실패하면 false (업데이트는 교체를 멈춤)
    pub fn save_runs_for_update(&self) -> bool {
        let now_ms = crate::sync::now_ms();
        let now = Instant::now();
        let runs: std::collections::BTreeMap<String, serde_json::Value> = self
            .rt
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.phase != Phase::Idle)
            .map(|(id, e)| (id.to_string(), serde_json::json!({ "snap": e.snapshot(now, now_ms), "remote": crate::sync::remote_run(*id), "rev": crate::sync::run_rev(*id) })))
            .collect();
        // count = 새 버전이 이어받아야 할 수 — 감시가 새 버전의 /api/update 와 맞춰 봄
        let text = serde_json::json!({ "saved_ms": now_ms, "count": runs.len(), "runs": runs }).to_string();
        let (path, tmp) = (handover_path(), store::dir().join("update-runs.json.tmp"));
        let r = std::fs::write(&tmp, &text)
            .and_then(|_| std::fs::read_to_string(&tmp))
            .and_then(|back| if back == text { Ok(()) } else { Err(std::io::Error::other("다시 읽은 내용이 다름")) })
            .and_then(|_| std::fs::rename(&tmp, &path));
        match r {
            Ok(()) => {
                log(format!("update: saved {} running timer(s) for handover", runs.len()));
                true
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                log(format!("update: saving running timers failed: {e}"));
                false
            }
        }
    }

    /// 시작할 때: 업데이트(또는 되돌리기) 직전 진행 상태 이어받기 (2분 안에 저장된 것만).
    /// - AfterUpdate: 이어받고 파일은 남김 — 새 버전이 망가져 되돌리면 옛 버전도 같은 파일을 읽음.
    ///   감시(--update-watch)가 새 버전 정상을 확인하면 지움
    /// - AfterRollback: 이어받고 지움
    /// - Normal(보통 실행): 이어받지 않음 — 남은 파일은 옛 상태라 지움
    /// 반환 = 이어받은 수 (None = 파일 없음 · 이어받지 않음)
    pub fn restore_runs_after_update(&self, mode: Handover) -> Option<usize> {
        let path = handover_path();
        let t = std::fs::read_to_string(&path).ok()?;
        if mode == Handover::Normal {
            let _ = std::fs::remove_file(&path);
            log("update: leftover handover file — ignored (normal start)");
            return None;
        }
        let v = match serde_json::from_str::<serde_json::Value>(&t) {
            Ok(v) => v,
            Err(e) => {
                log(format!("update: handover file unreadable ({e}) — ignored"));
                let _ = std::fs::remove_file(&path);
                return None;
            }
        };
        let now_ms = crate::sync::now_ms();
        let age = now_ms - v["saved_ms"].as_i64().unwrap_or(0);
        if !(-5_000..=120_000).contains(&age) {
            log(format!("update: handover file too old ({}s) — ignored", age / 1000));
            let _ = std::fs::remove_file(&path);
            return None;
        }
        let now = Instant::now();
        let mut n = 0;
        if let Some(map) = v["runs"].as_object() {
            let mut rt = self.rt.lock().unwrap();
            for (k, x) in map {
                let (Ok(id), Ok(sn)) = (k.parse::<Id>(), serde_json::from_value::<crate::engine::Snap>(x["snap"].clone())) else { continue };
                if let Some(e) = rt.get_mut(&id) {
                    e.restore(&sn, now, now_ms);
                    crate::sync::set_run_meta(id, x["rev"].as_i64().unwrap_or(0), x["remote"].as_bool().unwrap_or(false));
                    n += 1;
                }
            }
        }
        let expected = v["count"].as_u64().map(|c| c as usize).unwrap_or_else(|| v["runs"].as_object().map(|m| m.len()).unwrap_or(0));
        *self.handover.lock().unwrap() = Some((expected, n));
        if n == expected {
            log(format!("update: restored {n} running timer(s)"));
        } else {
            log(format!("update: restored only {n} of {expected} running timer(s)"));
        }
        if mode == Handover::AfterRollback {
            let _ = std::fs::remove_file(&path);
        }
        self.repaint();
        Some(n)
    }

    /// 다른 PC 에서 온 변경 — 다시 보내지 않음
    /// 반환 = 못 읽은 항목 키들. None = 업데이트 교체 중이라 **하나도 적용 안 함** (부른 쪽이 rev 를 소비하지 않고 보류)
    pub fn apply_remote(&self, items: &[(String, Option<serde_json::Value>)], runs: &[(Id, crate::engine::Snap)], now_ms: i64) -> Option<Vec<String>> {
        if self.refuse("change from other PC") {
            return None;
        }
        let hk_before = self.hotkey_sig();
        let alarms_before: Vec<AlarmDef> = self.data().alarms.clone();
        let mut failed = Vec::new();
        if !items.is_empty() {
            let mut d = self.data();
            failed = crate::sync::apply_items(&mut d, items);
            store::save(&d);
        }
        self.sync_runtime();
        if self.hotkey_sig() != hk_before {
            self.reload_hotkeys();
        }
        if !runs.is_empty() {
            let now = Instant::now();
            let mut stopped = Vec::new();
            {
                let mut rt = self.rt.lock().unwrap();
                for (id, sn) in runs {
                    if let Some(e) = rt.get_mut(id) {
                        let was = e.phase;
                        e.restore(sn, now, now_ms);
                        if e.phase.active() && !was.active() {
                            self.hidden_cards.lock().unwrap().remove(id);
                        }
                        if !e.phase.active() {
                            stopped.push(*id);
                        }
                    }
                }
            }
            // 다른 PC 에서 멈춤 · 처음으로 → 이 PC 의 완료 알림도 닫음
            for id in stopped {
                self.dismiss_remote(RingKind::Timer(id));
            }
            for (id, sn) in runs {
                log(format!("{} synced from other PC: {}", self.timer_name(*id), sn.phase));
            }
        }
        if !items.is_empty() {
            log(format!("sync: applied {} item(s) from other PC", items.len() - failed.len()));
            self.catch_remote_alarms(&alarms_before);
        }
        self.repaint();
        Some(failed)
    }

    /// 처음 합치기: 다른 PC(호스트)와 같은 항목은 이 PC 것을 빼고(호스트 것이 들어옴), 연동 타이머 · 단축키 맞춤
    pub fn merge_local(&self, remap: &[(String, Id, Id)], host_hotkeys: &[String]) {
        {
            let mut d = self.data();
            let path = store::dir().join(format!("data.before-sync-{}.json", Local::now().format("%Y%m%d-%H%M%S")));
            if let Ok(j) = serde_json::to_string_pretty(&*d) {
                let _ = std::fs::write(&path, j);
            }
            // 같은 항목 = 이 PC 것의 id 를 호스트 id 로 (카드 위치 같은 PC 별 값은 유지, 내용은 곧 호스트 것으로)
            let map = |p: &str, id: Id| remap.iter().find(|r| r.0 == p && r.1 == id).map(|r| r.2);
            for x in d.timers.iter_mut() {
                if let Some(n) = map("t", x.id) {
                    x.id = n;
                }
            }
            for x in d.alarms.iter_mut() {
                if let Some(n) = map("a", x.id) {
                    x.id = n;
                }
            }
            for x in d.reminders.iter_mut() {
                if let Some(n) = map("m", x.id) {
                    x.id = n;
                }
            }
            for x in d.countdowns.iter_mut() {
                if let Some(n) = map("c", x.id) {
                    x.id = n;
                }
            }
            for x in d.ddays.iter_mut() {
                if let Some(n) = map("d", x.id) {
                    x.id = n;
                }
            }
            for x in d.world.iter_mut() {
                if let Some(n) = map("w", x.id) {
                    x.id = n;
                }
            }
            for x in d.bed_presets.iter_mut() {
                if let Some(n) = map("p", x.id) {
                    x.id = n;
                }
            }
            if let Some(n) = d.settings.automation_timer.and_then(|a| map("t", a)) {
                d.settings.automation_timer = Some(n);
            }
            // 남은 이 PC 타이머의 단축키가 호스트 타이머와 겹치면 비움
            for t in d.timers.iter_mut().filter(|t| !remap.iter().any(|r| r.0 == "t" && r.2 == t.id)) {
                if host_hotkeys.contains(&t.hotkey_toggle) {
                    t.hotkey_toggle.clear();
                }
                if host_hotkeys.contains(&t.hotkey_reset) {
                    t.hotkey_reset.clear();
                }
            }
            store::save(&d);
            log(format!("sync merge: backup {}", path.display()));
        }
        self.sync_runtime();
    }

    /// 다른 PC 에서 닫은 알림
    pub fn dismiss_remote(&self, kind: RingKind) {
        self.dismiss_ex(kind, false);
    }

    fn hotkey_sig(&self) -> Vec<(Id, String, String)> {
        self.data().timers.iter().map(|t| (t.id, t.hotkey_toggle.clone(), t.hotkey_reset.clone())).collect()
    }

    pub fn reload_hotkeys(&self) {
        let tid = self.hotkey_tid.load(Ordering::Relaxed);
        if tid != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(tid, crate::hotkey::WM_RELOAD, 0, 0);
            }
        }
    }

    fn sync_runtime(&self) {
        let timers: Vec<(Id, Vec<Duration>, Opts)> = self
            .data()
            .timers
            .iter()
            .map(|t| {
                let o = Opts {
                    repeat: t.repeat,
                    warn: Duration::from_secs(t.warn_secs as u64),
                    warn_each: t.warn_each,
                    auto_advance: t.auto_advance,
                    hold: t.bed.is_some(),
                };
                (t.id, t.steps.iter().map(|s| Duration::from_secs(s.secs.max(1) as u64)).collect(), o)
            })
            .collect();
        // 잠금 순서 = data → rt (view() 와 같게). data 는 여기서 먼저 다 읽어 둔다
        let alarms: Vec<(Id, AlarmSig)> = self.data().alarms.iter().map(|a| (a.id, alarm_sig(a))).collect();
        let mut rt = self.rt.lock().unwrap();
        rt.retain(|id, _| timers.iter().any(|t| t.0 == *id));
        for (id, durs, o) in timers {
            match rt.get_mut(&id) {
                Some(e) => {
                    if e.durations != durs || e.opts != o {
                        e.set_steps(durs, o);
                    }
                }
                None => {
                    rt.insert(id, Engine::with_opts(durs, o));
                }
            }
        }
        drop(rt);
        let mut art = self.alarm_rt.lock().unwrap();
        art.retain(|id, _| alarms.iter().any(|(a, _)| a == id));
        // 시각 · 요일이 바뀐 알람만 다음 시각을 다시 계산. 전부 지우면 알람 시각을 막 지난 순간
        // 다른 변경(베드 · 타이머 · 연동)이 끼었을 때 now−1초 뒤로 다시 계산해 이번 알람을 건너뜀
        for (id, sig) in &alarms {
            if let Some(r) = art.get_mut(id) {
                if r.sig.as_ref() != Some(sig) {
                    r.next = None;
                }
            }
        }
    }

    pub fn upsert_timer(&self, t: TimerDef) {
        self.update(|d| match d.timers.iter_mut().find(|x| x.id == t.id) {
            Some(x) => *x = t,
            None => d.timers.push(t),
        });
    }

    pub fn delete_timer(&self, id: Id) {
        self.dismiss(RingKind::Timer(id));
        self.update(|d| {
            d.timers.retain(|t| t.id != id);
            if d.settings.automation_timer == Some(id) {
                d.settings.automation_timer = None;
            }
        });
    }

    pub fn upsert_alarm(&self, a: AlarmDef) {
        self.update(|d| match d.alarms.iter_mut().find(|x| x.id == a.id) {
            Some(x) => *x = a,
            None => d.alarms.push(a),
        });
    }

    pub fn delete_alarm(&self, id: Id) {
        self.dismiss(RingKind::Alarm(id));
        self.update(|d| d.alarms.retain(|a| a.id != id));
    }

    // ── 타이머 ─────────────────────────────────────────────

    pub fn cmd(&self, id: Id, c: Cmd, src: &str) {
        if self.refuse(&format!("{c:?} ({src})")) {
            return;
        }
        let ev = match self.rt.lock().unwrap().get_mut(&id) {
            Some(e) => e.command(c, Instant::now()),
            None => return,
        };
        if c == Cmd::Reset || c == Cmd::Toggle || c == Cmd::Start {
            self.dismiss(RingKind::Timer(id));
        }
        if ev.is_empty() {
            log(format!("{} {c:?} ({src}) -> no change", self.timer_name(id)));
        } else if let Some(sn) = self.run_snap(id) {
            crate::sync::local_run(id, &sn);
        }
        self.handle(id, ev, src);
        self.repaint();
    }

    // ── 치료실 베드 ─────────────────────────────────────────

    /// 베드 수 맞추기 — 모자라면 만들고, 남으면 쉬고 있는 베드만 지움. 프로그램이 없으면 기본 프로그램
    pub fn ensure_beds(&self, n: u32) {
        self.update(|d| {
            if d.bed_presets.is_empty() {
                d.bed_presets = crate::model::BedPreset::defaults();
            }
            let have: Vec<u32> = d.timers.iter().filter_map(|t| t.bed.as_ref().map(|b| b.no)).collect();
            for no in 1..=n {
                if !have.contains(&no) {
                    let mut t = TimerDef::simple(&format!("{no}번 베드"), 15 * 60, crate::model::PALETTE[(no as usize - 1) % crate::model::PALETTE.len()]);
                    t.card = crate::model::CardMode::Off;
                    t.notify = true;
                    t.warn_secs = 30;
                    t.warn_sound = "none".into(); // 베드 = 소리 없이 화면 효과만, 끝에 소리 · 음성
                    t.bed = Some(crate::model::BedInfo { no, ..Default::default() });
                    d.timers.push(t);
                }
            }
            d.timers.retain(|t| t.bed.as_ref().map(|b| b.no <= n || !b.patient.is_empty() || !b.program.is_empty()).unwrap_or(true));
        });
    }

    /// 베드 시작 — 프로그램(단계들) · 환자
    pub fn bed_start(&self, id: Id, program: &str, steps: Vec<crate::model::Step>, patient: &str, src: &str) {
        if steps.is_empty() {
            return;
        }
        let (program, patient) = (program.to_string(), patient.trim().to_string());
        self.update(|d| {
            if let Some(t) = d.timers.iter_mut().find(|t| t.id == id) {
                t.steps = steps;
                if let Some(b) = t.bed.as_mut() {
                    b.program = program;
                    b.patient = patient;
                }
            }
        });
        self.dismiss(RingKind::Timer(id));
        if self.view(id).map(|v| v.phase != Phase::Idle).unwrap_or(false) {
            self.cmd(id, Cmd::Reset, src);
        }
        self.cmd(id, Cmd::Start, src);
    }

    /// 베드 비우기 — 처음으로 + 환자 · 프로그램 지움
    pub fn bed_clear(&self, id: Id, src: &str) {
        self.dismiss(RingKind::Timer(id));
        self.cmd(id, Cmd::Reset, src);
        self.update(|d| {
            if let Some(b) = d.timers.iter_mut().find(|t| t.id == id).and_then(|t| t.bed.as_mut()) {
                b.patient.clear();
                b.program.clear();
                b.since.clear();
                b.note.clear();
            }
        });
    }

    fn bed_info(&self, id: Id) -> Option<crate::model::BedInfo> {
        self.data().timers.iter().find(|t| t.id == id).and_then(|t| t.bed.clone())
    }

    /// 환자가 베드에 들어옴 (접수 프로그램 연결) — 시작은 안 함. 반환 = 한 일
    pub fn bed_set_patient(&self, id: Id, name: &str, since: &str, note: &str, src: &str) -> &'static str {
        let (Some(v), Some(b)) = (self.view(id), self.bed_info(id)) else { return "no bed" };
        let name = name.trim().to_string();
        let set = |me: &Self| {
            let (n, s, t) = (name.clone(), since.to_string(), note.to_string());
            me.update(|d| {
                if let Some(bb) = d.timers.iter_mut().find(|t| t.id == id).and_then(|t| t.bed.as_mut()) {
                    bb.patient = n;
                    bb.since = s;
                    bb.note = t;
                }
            });
        };
        match v.phase {
            Phase::Running | Phase::Paused => {
                if b.patient.is_empty() || b.patient == name {
                    set(self);
                    "updated"
                } else {
                    "busy" // 다른 환자 치료 중 — 그대로
                }
            }
            Phase::Done => {
                if b.patient == name {
                    "same"
                } else {
                    // 지난 치료 끝난 베드에 새 환자
                    self.bed_clear(id, src);
                    set(self);
                    "replaced"
                }
            }
            Phase::Idle => {
                if b.patient == name && b.since == since && b.note == note {
                    "same"
                } else {
                    set(self);
                    "set"
                }
            }
        }
    }

    /// 환자가 베드에서 나감 (접수 프로그램 연결) — 끝난 베드 · 시작 안 한 베드만 비움, 치료 중이면 그대로
    pub fn bed_vacate(&self, id: Id, name: &str, src: &str) -> &'static str {
        let (Some(v), Some(b)) = (self.view(id), self.bed_info(id)) else { return "no bed" };
        let matches = name.trim().is_empty() || b.patient == name.trim();
        match v.phase {
            Phase::Running | Phase::Paused => "treating",
            _ if !matches => "other patient",
            Phase::Done => {
                self.bed_clear(id, src);
                "cleared"
            }
            Phase::Idle => {
                if b.patient.is_empty() && b.program.is_empty() {
                    "empty"
                } else {
                    self.bed_clear(id, src);
                    "cleared"
                }
            }
        }
    }

    /// N분 더 — 진행 중이면 마지막 단계를 늘림, 끝났으면 「연장」 단계로 다시 시작
    pub fn bed_extend(&self, id: Id, mins: u32, src: &str) {
        let Some(v) = self.view(id) else { return };
        if v.phase == Phase::Done || v.phase == Phase::Idle {
            let (prog, pat) = self.data().timers.iter().find(|t| t.id == id).and_then(|t| t.bed.clone()).map(|b| (b.program, b.patient)).unwrap_or_default();
            let prog = if prog.is_empty() { format!("{mins}분") } else if prog.ends_with("연장") { prog } else { format!("{prog} · 연장") };
            self.bed_start(id, &prog, vec![crate::model::Step { name: "연장".into(), secs: mins * 60, sound: "chime".into() }], &pat, src);
        } else {
            self.update(|d| {
                if let Some(s) = d.timers.iter_mut().find(|t| t.id == id).and_then(|t| t.steps.last_mut()) {
                    s.secs += mins * 60;
                }
            });
            log(format!("{} +{mins}분 ({src})", self.timer_name(id)));
        }
    }

    /// 모래시계 뒤집기 — 대기·완료면 시작, 진행 중이면 지금 단계를 처음부터 (일시정지였으면 이어서)
    pub fn flip(&self, id: Id) {
        let Some(v) = self.view(id) else { return };
        match v.phase {
            Phase::Idle | Phase::Done => self.cmd(id, Cmd::Start, "flip"),
            Phase::Running => self.cmd(id, Cmd::Goto(v.idx), "flip"),
            Phase::Paused => {
                self.cmd(id, Cmd::Goto(v.idx), "flip");
                self.cmd(id, Cmd::Resume, "flip");
            }
        }
    }

    /// 떠 있는 카드 닫기 — 그 타이머를 다시 시작하면 다시 보임
    pub fn hide_card(&self, id: Id) {
        self.opened_cards.lock().unwrap().remove(&id);
        self.hidden_cards.lock().unwrap().insert(id);
        self.repaint();
    }

    /// 카드 다시 열기 (진행 중이든 아니든)
    pub fn open_card(&self, id: Id) {
        self.hidden_cards.lock().unwrap().remove(&id);
        self.opened_cards.lock().unwrap().insert(id);
        self.repaint();
    }

    /// 닫은 카드 모두 다시 열기 (트레이 메뉴)
    pub fn reopen_closed_cards(&self) -> usize {
        let ids: Vec<Id> = self.hidden_cards.lock().unwrap().drain().collect();
        let n = ids.len();
        self.opened_cards.lock().unwrap().extend(ids);
        self.repaint();
        n
    }

    pub fn card_opened(&self, id: Id) -> bool {
        self.opened_cards.lock().unwrap().contains(&id)
    }

    pub fn card_hidden(&self, id: Id) -> bool {
        self.hidden_cards.lock().unwrap().contains(&id)
    }

    fn timer_name(&self, id: Id) -> String {
        self.data().timers.iter().find(|t| t.id == id).map(|t| t.name.clone()).unwrap_or_default()
    }

    pub fn view(&self, id: Id) -> Option<TimerView> {
        let d = self.data();
        let t = d.timers.iter().find(|t| t.id == id)?;
        let rt = self.rt.lock().unwrap();
        let e = rt.get(&id)?;
        Some(make_view(t, e, Instant::now()))
    }

    pub fn views(&self) -> Vec<TimerView> {
        let d = self.data();
        let rt = self.rt.lock().unwrap();
        let now = Instant::now();
        d.timers.iter().filter_map(|t| rt.get(&t.id).map(|e| make_view(t, e, now))).collect()
    }

    fn add_stat(&self, id: Id, f: impl FnOnce(&mut DayStat)) {
        let today = Local::now().format("%Y-%m-%d").to_string();
        let mut s = self.stats.lock().unwrap();
        f(s.days.entry(today).or_default().entry(id.to_string()).or_default());
        while s.days.len() > 120 {
            let first = s.days.keys().next().cloned().unwrap();
            s.days.remove(&first);
        }
        if let Ok(j) = serde_json::to_string(&*s) {
            let _ = std::fs::write(stats_path(), j);
        }
    }

    pub fn today(&self, id: Id) -> DayStat {
        let today = Local::now().format("%Y-%m-%d").to_string();
        self.stats.lock().unwrap().days.get(&today).and_then(|m| m.get(&id.to_string())).copied().unwrap_or_default()
    }

    pub fn automation_id(&self) -> Option<Id> {
        let d = self.data();
        d.settings
            .automation_timer
            .filter(|id| d.timers.iter().any(|t| t.id == *id))
            .or_else(|| d.timers.first().map(|t| t.id))
    }

    fn handle(&self, id: Id, ev: Vec<Event>, src: &str) {
        let Some(t) = self.data().timers.iter().find(|t| t.id == id).cloned() else { return };
        let mut sound: Option<usize> = None;
        // 다른 PC 에서 시작한 타이머 — 이 PC 소리는 설정에 따라
        let muted = crate::sync::remote_run(id) && !self.data().settings.sync.remote_sound;
        for e in &ev {
            match e {
                Event::Started => {
                    self.hidden_cards.lock().unwrap().remove(&id);
                    let s = self.rt.lock().unwrap().get(&id).map(|e| e.chain_start_unix).unwrap_or(0);
                    log(format!("{} start ({src}) chain_start_unix={s}", t.name));
                }
                Event::StepEnded(i) => {
                    sound = Some(*i);
                    let secs = t.steps.get(*i).map(|s| s.secs).unwrap_or(0);
                    let focus = t.pomodoro.is_some() && t.steps.get(*i).map(|s| s.name.starts_with("집중")).unwrap_or(false);
                    self.add_stat(id, |st| {
                        st.secs += secs;
                        if focus {
                            st.focus_count += 1;
                            st.focus_secs += secs;
                        }
                    });
                    log(format!("{} step {}/{} done: {}", t.name, i + 1, t.steps.len(), t.steps.get(*i).map(|s| s.name.as_str()).unwrap_or("")));
                }
                Event::Finished => {
                    log(format!("{} finished", t.name));
                    self.add_stat(id, |st| st.completes += 1);
                    // 다른 PC 에서 시작한 타이머는 설정을 켠 PC 에서만 완료 창 (소리와 같은 설정)
                    if let Some(b) = &t.bed {
                        if !muted {
                            let mut sub = vec![];
                            if !b.patient.trim().is_empty() {
                                sub.push(b.patient.trim().to_string());
                            }
                            if !b.program.is_empty() {
                                sub.push(format!("{} 끝", b.program));
                            }
                            self.push_ring(RingKind::Timer(id), format!("{} 끝", t.name), if sub.is_empty() { "치료 끝".into() } else { sub.join(" · ") }, None);
                            if self.data().settings.bed_voice {
                                crate::tts::speak(&format!("{} 치료가 끝났습니다", t.name), self.data().settings.volume);
                            }
                        }
                    } else if t.notify && !muted {
                        self.push_ring(RingKind::Timer(id), "타이머 완료".into(), t.name.clone(), None);
                    }
                }
                Event::Looped => {
                    log(format!("{} loop", t.name));
                    self.add_stat(id, |st| st.completes += 1);
                }
                Event::Jumped(i) => log(format!("{} jump to step {} ({src})", t.name, i + 1)),
                Event::Warn(_, _) if muted => {}
                Event::Warn(i, s) => {
                    if *s == t.warn_secs {
                        log(format!("{} countdown {}s before end of step {}", t.name, s, i + 1));
                    }
                    // 옛 설정값(한 번 울리던 예고음)은 짧은 「삐」로
                    let base = match t.warn_sound.as_str() {
                        "" | "warn" | "countdown" => "tick".to_string(),
                        x => x.to_string(),
                    };
                    // 마지막 1초는 높은 음
                    let snd = if *s <= 1 && base.starts_with("tick") { format!("{base}-hi") } else { base };
                    let vol = self.data().settings.volume;
                    audio::play(&snd, PlayOpts { volume: vol, repeat: 1, looping: false, max: Duration::ZERO });
                }
                Event::Waiting(i) => log(format!("{} waiting to start step {}", t.name, i + 1)),
                Event::Paused => log(format!("{} pause ({src})", t.name)),
                Event::Resumed => log(format!("{} resume ({src})", t.name)),
                Event::Reset => log(format!("{} reset ({src})", t.name)),
                Event::Skipped(i) => log(format!("{} skip step {} ({src})", t.name, i + 1)),
            }
        }
        // 절전 복귀 등으로 여러 단계를 한 번에 넘으면 소리는 마지막 한 번만
        if let Some(i) = sound.filter(|_| !muted) {
            if let Some(s) = t.steps.get(i) {
                let vol = self.data().settings.volume;
                audio::play(&s.sound, PlayOpts { volume: vol, repeat: t.sound_repeat, looping: false, max: Duration::ZERO });
            }
        }
    }

    // ── 알람 · 울림 ───────────────────────────────────────

    pub fn next_alarm(&self, id: Id) -> Option<DateTime<Local>> {
        let a = self.data().alarms.iter().find(|a| a.id == id).cloned()?;
        if !a.enabled {
            return None;
        }
        let mut art = self.alarm_rt.lock().unwrap();
        let r = art.entry(id).or_default();
        // tick_alarms 와 같은 기준 (화면이 먼저 계산해도 막 지난 알람을 건너뛰지 않게)
        if r.next.is_none() || r.sig != Some(alarm_sig(&a)) {
            r.next = alarm::next_fire(&a, Local::now() - chrono::Duration::seconds(1));
            r.sig = Some(alarm_sig(&a));
        }
        match (r.next, r.snooze) {
            (Some(n), Some(s)) => Some(n.min(s)),
            (n, s) => n.or(s),
        }
    }

    fn push_ring(&self, kind: RingKind, title: String, subtitle: String, sound: Option<String>) {
        self.push_ring_ex(kind, title, subtitle, sound, true);
    }

    /// looping = 끌 때까지 계속 (최대 10분), false = 한 번만
    fn push_ring_ex(&self, kind: RingKind, title: String, subtitle: String, sound: Option<String>, looping: bool) {
        let vol = self.data().settings.volume;
        let stop = match sound {
            Some(s) => audio::play(&s, PlayOpts { volume: vol, repeat: 1, looping, max: Duration::from_secs(if looping { 600 } else { 0 }) }),
            None => Arc::new(AtomicBool::new(true)),
        };
        let mut rings = self.rings.lock().unwrap();
        if let Some(old) = rings.iter().position(|r| r.kind == kind) {
            rings[old].stop.store(true, Ordering::Relaxed);
            rings.remove(old);
        }
        rings.push(Ring { kind, title, subtitle, at: Local::now(), since: Instant::now(), stop });
        drop(rings);
        self.repaint();
    }

    pub fn rings(&self) -> Vec<(RingKind, String, String, DateTime<Local>)> {
        self.rings.lock().unwrap().iter().map(|r| (r.kind, r.title.clone(), r.subtitle.clone(), r.at)).collect()
    }

    pub fn dismiss(&self, kind: RingKind) {
        self.dismiss_ex(kind, true);
    }

    fn dismiss_ex(&self, kind: RingKind, broadcast: bool) {
        let mut rings = self.rings.lock().unwrap();
        let mut removed = false;
        if let Some(i) = rings.iter().position(|r| r.kind == kind) {
            rings[i].stop.store(true, Ordering::Relaxed);
            rings.remove(i);
            removed = true;
            if let RingKind::Alarm(id) = kind {
                log(format!("alarm {id} dismissed"));
            }
        }
        drop(rings);
        if removed && broadcast {
            crate::sync::local_ring_off(kind);
        }
        self.repaint();
    }

    pub fn snooze(&self, id: Id) {
        let min = self.data().alarms.iter().find(|a| a.id == id).map(|a| a.snooze_min.max(1)).unwrap_or(5);
        self.dismiss(RingKind::Alarm(id));
        self.alarm_rt.lock().unwrap().entry(id).or_default().snooze = Some(Local::now() + chrono::Duration::minutes(min as i64));
        log(format!("alarm {id} snoozed {min} min"));
    }

    // ── 미리 듣기 ─────────────────────────────────────────

    pub fn preview(&self, sound: &str) {
        self.stop_preview();
        let vol = self.data().settings.volume;
        *self.preview.lock().unwrap() =
            Some(audio::play(sound, PlayOpts { volume: vol, repeat: 1, looping: false, max: Duration::ZERO }));
    }

    pub fn stop_preview(&self) {
        if let Some(s) = self.preview.lock().unwrap().take() {
            s.store(true, Ordering::Relaxed);
        }
    }

    // ── 100ms 마다 ────────────────────────────────────────

    pub fn tick(&self) {
        let now = Instant::now();
        let evs: Vec<(Id, Vec<Event>)> = {
            let mut rt = self.rt.lock().unwrap();
            rt.iter_mut().map(|(id, e)| (*id, e.tick(now))).filter(|(_, v)| !v.is_empty()).collect()
        };
        let changed = !evs.is_empty();
        for (id, ev) in evs {
            self.handle(id, ev, "timer");
        }
        self.tick_alarms();
        self.tick_reminders();
        self.tick_countdowns();
        self.tick_ddays();
        // 10분 넘게 울린 건 정리
        let stale: Vec<RingKind> =
            self.rings.lock().unwrap().iter().filter(|r| r.since.elapsed() > Duration::from_secs(600)).map(|r| r.kind).collect();
        for k in stale {
            log(format!("{k:?} auto-dismissed after 10 min"));
            self.dismiss(k);
        }
        if changed {
            self.repaint();
        }
    }

    // ── 리마인더 ─────────────────────────────────────────

    pub fn upsert_reminder(&self, mut r: Reminder) {
        r.modified = unix_now();
        self.rem_fired.lock().unwrap().remove(&r.id);
        self.update(|d| match d.reminders.iter_mut().find(|x| x.id == r.id) {
            Some(x) => *x = r,
            None => d.reminders.push(r),
        });
        crate::todo::nudge();
    }

    pub fn delete_reminder(&self, id: Id) {
        self.dismiss(RingKind::Reminder(id));
        self.update(|d| {
            if let Some(r) = d.reminders.iter().find(|r| r.id == id) {
                if let (Some(l), Some(t)) = (r.todo_list.clone(), r.todo_id.clone()) {
                    d.todo_deleted.push((l, t));
                }
            }
            d.reminders.retain(|r| r.id != id);
        });
        crate::todo::nudge();
    }

    /// 완료 — 반복이면 다음 날짜로 넘김
    pub fn complete_reminder(&self, id: Id) {
        self.dismiss(RingKind::Reminder(id));
        let now = Local::now();
        self.update(|d| {
            if let Some(r) = d.reminders.iter_mut().find(|r| r.id == id) {
                r.modified = unix_now();
                match (r.repeat, r.due.as_deref().and_then(parse_due)) {
                    (rep, Some(due)) if rep != Repeat::None => {
                        let mut n = next_repeat(due, rep);
                        while n <= now.naive_local() {
                            n = next_repeat(n, rep);
                        }
                        r.due = Some(fmt_due(n));
                    }
                    _ => {
                        r.done = true;
                        r.done_at = Some(now.format("%Y-%m-%dT%H:%M").to_string());
                    }
                }
            }
        });
        log(format!("reminder {id} completed"));
        crate::todo::nudge();
    }

    pub fn uncomplete_reminder(&self, id: Id) {
        self.update(|d| {
            if let Some(r) = d.reminders.iter_mut().find(|r| r.id == id) {
                r.done = false;
                r.done_at = None;
                r.modified = unix_now();
            }
        });
        crate::todo::nudge();
    }

    pub fn snooze_reminder(&self, id: Id, mins: i64) {
        self.dismiss(RingKind::Reminder(id));
        let due = fmt_due((Local::now() + chrono::Duration::minutes(mins)).naive_local());
        self.update(|d| {
            if let Some(r) = d.reminders.iter_mut().find(|r| r.id == id) {
                r.due = Some(due.clone());
                r.modified = unix_now();
            }
        });
        log(format!("reminder {id} snoozed {mins} min"));
        crate::todo::nudge();
    }

    fn tick_reminders(&self) {
        let now = Local::now().naive_local();
        let due: Vec<Reminder> = self
            .data()
            .reminders
            .iter()
            .filter(|r| !r.done)
            .filter(|r| r.due.as_deref().and_then(parse_due).map(|d| d <= now).unwrap_or(false))
            .cloned()
            .collect();
        for r in due {
            let key = r.due.clone().unwrap_or_default();
            {
                let mut fired = self.rem_fired.lock().unwrap();
                if fired.get(&r.id) == Some(&key) {
                    continue;
                }
                fired.insert(r.id, key.clone());
            }
            let d = parse_due(&key).unwrap();
            // 컴퓨터가 꺼져 있던 동안 지난 건 12시간 안이면 울림, 더 오래면 조용히 넘김
            if now - d > chrono::Duration::hours(12) {
                continue;
            }
            log(format!("reminder '{}' ringing ({key})", r.title));
            let sub = if r.notes.trim().is_empty() { format!("리마인더 · {}", d.format("%H:%M")) } else { format!("리마인더 · {} · {}", d.format("%H:%M"), r.notes.lines().next().unwrap_or("")) };
            self.push_ring(RingKind::Reminder(r.id), r.title.clone(), sub, Some(r.sound.clone()));
        }
    }

    // ── 카운트다운 ───────────────────────────────────────

    pub fn upsert_countdown(&self, c: crate::model::Countdown) {
        self.update(|d| match d.countdowns.iter_mut().find(|x| x.id == c.id) {
            Some(x) => *x = c,
            None => d.countdowns.push(c),
        });
    }

    pub fn delete_countdown(&self, id: Id) {
        self.dismiss(RingKind::Countdown(id));
        self.update(|d| d.countdowns.retain(|c| c.id != id));
    }

    fn tick_countdowns(&self) {
        let now = Local::now().naive_local();
        let due: Vec<crate::model::Countdown> = self
            .data()
            .countdowns
            .iter()
            .filter(|c| !c.fired && c.target_dt().map(|t| t <= now).unwrap_or(false))
            .cloned()
            .collect();
        if due.is_empty() {
            return;
        }
        let ids: Vec<Id> = due.iter().map(|c| c.id).collect();
        self.update_internal(|d| {
            for c in d.countdowns.iter_mut().filter(|c| ids.contains(&c.id)) {
                c.fired = true;
            }
        });
        for c in due {
            let t = c.target_dt().unwrap();
            // 컴퓨터가 꺼져 있던 동안 지난 건 12시간 안이면 울림, 더 오래면 조용히 넘김
            if !c.notify || now - t > chrono::Duration::hours(12) {
                log(format!("countdown '{}' reached ({}) — silent", c.title, c.target));
                continue;
            }
            log(format!("countdown '{}' reached ({}) ringing", c.title, c.target));
            let sub = format!("카운트다운 · {} {}", crate::dday::date_ko(t.date(), now.date()), t.format("%H:%M"));
            self.push_ring(RingKind::Countdown(c.id), c.title.clone(), sub, Some(c.sound.clone()));
        }
    }

    // ── 디데이 알림 ─────────────────────────────────────

    pub fn upsert_dday(&self, mut v: crate::model::Dday) {
        // 저장 시점에 이미 지난 알림은 울리지 않음 (오늘 15시에 만든 「오늘 09:00」 알림 등)
        let now = Local::now().naive_local();
        for a in crate::dday::due_alerts(&v, now) {
            if !v.fired.contains(&a.key) {
                v.fired.push(a.key);
            }
        }
        self.update(|d| match d.ddays.iter_mut().find(|x| x.id == v.id) {
            Some(x) => *x = v,
            None => d.ddays.push(v),
        });
    }

    pub fn has_dday_snooze(&self) -> bool {
        !self.dday_snooze.lock().unwrap().is_empty()
    }

    /// 디데이 알림 「N분 뒤 다시」
    pub fn snooze_dday(&self, id: Id, mins: i64) {
        let sub = self.rings().into_iter().find(|r| r.0 == RingKind::Dday(id)).map(|r| r.2).unwrap_or_default();
        self.dismiss(RingKind::Dday(id));
        let at = Local::now().naive_local() + chrono::Duration::minutes(mins);
        self.dday_snooze.lock().unwrap().insert(id, (at, sub));
        log(format!("dday {id} snoozed {mins} min"));
    }

    pub fn delete_dday(&self, id: Id) {
        self.dday_snooze.lock().unwrap().remove(&id);
        self.dismiss(RingKind::Dday(id));
        self.update(|d| d.ddays.retain(|x| x.id != id));
    }

    fn tick_ddays(&self) {
        let now = Local::now().naive_local();
        // 다시 알림
        let snoozed: Vec<(Id, String)> = {
            let mut sn = self.dday_snooze.lock().unwrap();
            let due: Vec<(Id, String)> = sn.iter().filter(|(_, v)| v.0 <= now).map(|(k, v)| (*k, v.1.clone())).collect();
            for (k, _) in &due {
                sn.remove(k);
            }
            due
        };
        for (id, sub) in snoozed {
            let Some(d) = self.data().ddays.iter().find(|x| x.id == id).cloned() else { continue };
            log(format!("dday '{}' snooze ringing", d.title));
            self.push_ring_ex(RingKind::Dday(id), d.title.clone(), sub, Some(d.sound.clone()), !d.ring_once);
        }
        let mut fire: Vec<(crate::model::Dday, crate::dday::Alert)> = Vec::new();
        for d in self.data().ddays.iter().filter(|d| d.notify) {
            for a in crate::dday::due_alerts(d, now) {
                if !d.fired.contains(&a.key) {
                    fire.push((d.clone(), a));
                }
            }
        }
        if fire.is_empty() {
            return;
        }
        self.update_internal(|data| {
            for (d, a) in &fire {
                if let Some(x) = data.ddays.iter_mut().find(|x| x.id == d.id) {
                    x.fired.push(a.key.clone());
                    let n = x.fired.len();
                    if n > 20 {
                        x.fired.drain(..n - 20);
                    }
                }
            }
        });
        // 같은 디데이 알림이 겹치면 (예: 1일 전 + 그날) 가까운 것 하나만
        let mut seen: Vec<Id> = Vec::new();
        fire.sort_by_key(|(_, a)| a.before);
        for (d, a) in fire {
            if seen.contains(&d.id) {
                continue;
            }
            seen.push(d.id);
            let day = crate::dday::date_ko(a.date, now.date());
            let sub = match (a.before, d.mode) {
                (0, crate::model::DdayMode::Until) => format!("디데이 · 오늘이 그날 ({day})"),
                (0, crate::model::DdayMode::Since) => format!("디데이 · 오늘 {}", a.label),
                (0, crate::model::DdayMode::Yearly) => format!("디데이 · 오늘 {}", a.label),
                (n, crate::model::DdayMode::Until) => format!("디데이 · D-{n} ({day})"),
                (n, _) => format!("디데이 · {} D-{n} ({day})", a.label),
            };
            log(format!("dday '{}' alert {} ringing", d.title, a.key));
            self.push_ring_ex(RingKind::Dday(d.id), d.title.clone(), sub, Some(d.sound.clone()), !d.ring_once);
        }
    }

    fn ring_alarm(&self, a: &AlarmDef) {
        self.alarm_rt.lock().unwrap().entry(a.id).or_default().rang = Some(Local::now());
        let title = format!("{:02}:{:02}", a.hour, a.minute);
        let sub = if a.label.trim().is_empty() { "알람".to_string() } else { a.label.clone() };
        log(format!("alarm {title} '{sub}' ringing"));
        self.push_ring(RingKind::Alarm(a.id), title, sub, Some(a.sound.clone()));
    }

    /// 연동: 다른 PC 가 방금 울리고 끈 일회성 알람 — 이 PC 가 아직 안 울렸으면 같이 울림
    fn catch_remote_alarms(&self, before: &[AlarmDef]) {
        let now = Local::now();
        let after: Vec<AlarmDef> = self.data().alarms.clone();
        for a in after.iter().filter(|a| !a.enabled && !a.days.iter().any(|d| *d)) {
            let Some(old) = before.iter().find(|b| b.id == a.id) else { continue };
            if !old.enabled {
                continue;
            }
            // 오늘 그 시각이 지금부터 2분 안쪽으로 지났나
            let Some(t) = now.date_naive().and_hms_opt(a.hour, a.minute, 0).and_then(|t| Local.from_local_datetime(&t).earliest()) else { continue };
            let ago = now - t;
            if ago < chrono::Duration::zero() || ago > chrono::Duration::minutes(2) {
                continue;
            }
            let rang = self.alarm_rt.lock().unwrap().get(&a.id).and_then(|r| r.rang).map(|r| now - r < chrono::Duration::minutes(3)).unwrap_or(false);
            if !rang {
                log(format!("alarm {} rang on other PC — ringing here too", a.id));
                self.ring_alarm(a);
            }
        }
    }

    fn tick_alarms(&self) {
        let now = Local::now();
        let alarms: Vec<AlarmDef> = self.data().alarms.iter().filter(|a| a.enabled).cloned().collect();
        let mut fire: Vec<AlarmDef> = Vec::new();
        let mut disable: Vec<Id> = Vec::new();
        {
            let mut art = self.alarm_rt.lock().unwrap();
            for a in &alarms {
                let r = art.entry(a.id).or_default();
                if r.sig != Some(alarm_sig(a)) {
                    r.next = None;
                }
                if r.next.is_none() {
                    r.next = alarm::next_fire(a, now - chrono::Duration::seconds(1));
                    r.sig = Some(alarm_sig(a));
                }
                let mut due = false;
                if let Some(n) = r.next {
                    if n <= now {
                        // 절전 등으로 30분 넘게 지난 건 건너뜀
                        due = now - n < chrono::Duration::minutes(30);
                        if !due {
                            log(format!("alarm {} missed ({})", a.label, n.format("%m-%d %H:%M")));
                        }
                        r.next = alarm::next_fire(a, now);
                        if !a.days.iter().any(|d| *d) {
                            disable.push(a.id);
                        }
                    }
                }
                if let Some(s) = r.snooze {
                    if s <= now {
                        due = true;
                        r.snooze = None;
                    }
                }
                if due {
                    fire.push(a.clone());
                }
            }
        }
        for a in fire {
            self.ring_alarm(&a);
        }
        if !disable.is_empty() {
            self.update_internal(|d| {
                for a in d.alarms.iter_mut().filter(|a| disable.contains(&a.id)) {
                    a.enabled = false;
                }
            });
        }
    }

    // ── API ──────────────────────────────────────────────

    pub fn status_json(&self, id: Option<Id>) -> serde_json::Value {
        let Some(v) = id.and_then(|i| self.view(i)) else {
            return serde_json::json!({ "error": "no timer", "version": env!("CARGO_PKG_VERSION") });
        };
        let hk = self.data().timers.iter().find(|t| t.id == v.id).map(|t| t.hotkey_toggle.clone()).unwrap_or_default();
        serde_json::json!({
            "id": v.id.to_string(),
            "name": v.name,
            "phase": v.phase.as_str(),
            "running": v.phase == Phase::Running,
            "step": if v.phase == Phase::Idle { 0 } else { v.idx + 1 },
            "step_count": v.n,
            "step_name": if v.phase == Phase::Idle { String::new() } else { v.step_name.clone() },
            "next_name": v.next_name,
            "step_remaining": (v.step_rem.as_secs_f32() * 10.0).round() / 10.0,
            "total_remaining": (v.total_rem.as_secs_f32() * 10.0).round() / 10.0,
            "chain_start_unix": v.chain_start_unix,
            "now_unix": unix_now(),
            "hotkeys": hk,
            "version": env!("CARGO_PKG_VERSION"),
        })
    }
}

fn make_view(t: &TimerDef, e: &Engine, now: Instant) -> TimerView {
    let n = t.steps.len().max(1);
    let idx = e.idx.min(n - 1);
    TimerView {
        id: t.id,
        name: t.name.clone(),
        color: t.color.clone(),
        phase: e.phase,
        idx,
        n,
        step_name: t.steps.get(idx).map(|s| s.name.clone()).unwrap_or_default(),
        next_name: if e.phase.active() { t.steps.get(idx + 1).map(|s| s.name.clone()) } else { None },
        step_rem: e.step_remaining(now),
        total_rem: e.total_remaining(now),
        total: e.total(),
        frac: e.step_fraction(now),
        step_secs: t.steps.iter().map(|s| s.secs.max(1)).collect(),
        chain_start_unix: e.chain_start_unix,
        loops: e.loops,
        waiting: e.waiting,
        epoch: e.epoch,
        done_for: e.done_elapsed(now),
    }
}

pub fn parse_due(s: &str) -> Option<chrono::NaiveDateTime> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").ok()
}

pub fn fmt_due(d: chrono::NaiveDateTime) -> String {
    d.format("%Y-%m-%dT%H:%M").to_string()
}

pub fn next_repeat(d: chrono::NaiveDateTime, rep: Repeat) -> chrono::NaiveDateTime {
    use chrono::Datelike;
    match rep {
        Repeat::None => d,
        Repeat::Daily => d + chrono::Duration::days(1),
        Repeat::Weekly => d + chrono::Duration::days(7),
        Repeat::Weekdays => {
            let mut n = d + chrono::Duration::days(1);
            while n.weekday().num_days_from_monday() >= 5 {
                n += chrono::Duration::days(1);
            }
            n
        }
        Repeat::Monthly => d.checked_add_months(chrono::Months::new(1)).unwrap_or(d + chrono::Duration::days(30)),
    }
}

#[cfg(test)]
mod rem_tests {
    use super::*;
    #[test]
    fn repeats() {
        let d = parse_due("2026-11-20T09:00").unwrap(); // 금요일
        assert_eq!(fmt_due(next_repeat(d, Repeat::Weekdays)), "2026-11-23T09:00");
        assert_eq!(fmt_due(next_repeat(d, Repeat::Daily)), "2026-11-21T09:00");
        assert_eq!(fmt_due(next_repeat(d, Repeat::Monthly)), "2026-12-20T09:00");
        let e = parse_due("2026-01-31T08:30").unwrap();
        assert_eq!(fmt_due(next_repeat(e, Repeat::Monthly)), "2026-02-28T08:30");
    }
}

#[cfg(test)]
mod bed_tests {
    use super::*;

    // TEMPO_DIR(프로세스 전체 환경 변수)를 쓰는 시험끼리 겹치지 않게
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn update_handover_keeps_running_timers() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-handover-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let data = Data { timers: vec![TimerDef::simple("라면", 180, "#5B8DEF")], ..Data::seed() };
        let id = data.timers[0].id;
        let a = Core::new(data.clone(), (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        a.cmd(id, Cmd::Start, "t");
        std::thread::sleep(Duration::from_millis(1200));
        let before = a.view(id).unwrap().total_rem;
        assert!(a.save_runs_for_update());
        // 새 버전 = 같은 데이터로 새로 켜짐 → 이어받음
        let b = Core::new(data.clone(), (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(b.view(id).unwrap().phase, Phase::Idle);
        assert_eq!(b.restore_runs_after_update(Handover::AfterUpdate), Some(1));
        assert_eq!(*b.handover.lock().unwrap(), Some((1, 1)), "감시에게 알릴 (예정, 이어받음)");
        let v = b.view(id).unwrap();
        assert_eq!(v.phase, Phase::Running);
        assert!((v.total_rem.as_secs_f32() - before.as_secs_f32()).abs() < 0.5, "{:?} vs {:?}", v.total_rem, before);
        // 새 버전이 망가져 되돌리면 옛 버전도 같은 파일을 읽음 (감시가 정상을 확인하기 전엔 남아 있음)
        assert!(dir.join("update-runs.json").exists());
        let c = Core::new(data.clone(), (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(c.restore_runs_after_update(Handover::AfterRollback), Some(1));
        assert_eq!(c.view(id).unwrap().phase, Phase::Running);
        assert!(!dir.join("update-runs.json").exists());
        // 보통 실행은 남은 파일을 이어받지 않고 지움 (옛 상태로 타이머가 다시 돌지 않게)
        assert!(a.save_runs_for_update());
        let d = Core::new(data, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        assert_eq!(d.restore_runs_after_update(Handover::Normal), None);
        assert_eq!(d.view(id).unwrap().phase, Phase::Idle);
        assert!(!dir.join("update-runs.json").exists());
        // 못 쓰면 false (업데이트는 교체를 멈춤) — 임시 파일 자리에 폴더를 두어 쓰기 실패 흉내
        std::fs::create_dir_all(dir.join("update-runs.json.tmp")).unwrap();
        assert!(!a.save_runs_for_update());
        assert!(!dir.join("update-runs.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrelated_change_keeps_due_alarm() {
        // 알람 시각을 넘긴 뒤 tick 전에 다른 변경(베드 · 타이머 · 연동)이 끼어도 이번 알람을 놓치지 않음
        use chrono::Timelike;
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-alarm-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let due = Local::now() - chrono::Duration::minutes(10); // 절전 복귀 등으로 tick 이 늦은 상황
        let mut a = AlarmDef::new();
        a.hour = due.hour();
        a.minute = due.minute();
        a.days = [true; 7];
        a.sound = "none".into();
        let aid = a.id;
        let core = Core::new(Data { timers: vec![], alarms: vec![a.clone()], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        // 마지막 tick 때 계산해 둔 다음 시각 = 그 알람 (이미 지남, 30분 안)
        let at = alarm::next_fire(&a, due - chrono::Duration::minutes(1)).unwrap();
        {
            let mut art = core.alarm_rt.lock().unwrap();
            let r = art.entry(aid).or_default();
            r.next = Some(at);
            r.sig = Some(alarm_sig(&a));
        }
        core.ensure_beds(2); // 알람과 무관한 변경
        core.tick_alarms();
        assert!(core.rings().iter().any(|r| r.0 == RingKind::Alarm(aid)), "알람이 울려야 함");
        // 알람 자체를 바꾸면 다시 계산 (옛 시각으로 울리지 않음)
        core.dismiss(RingKind::Alarm(aid));
        core.alarm_rt.lock().unwrap().get_mut(&aid).unwrap().next = Some(at);
        let mut b = a.clone();
        b.hour = (due.hour() + 12) % 24;
        core.upsert_alarm(b);
        core.tick_alarms();
        assert!(!core.rings().iter().any(|r| r.0 == RingKind::Alarm(aid)), "바뀐 알람은 옛 시각으로 울리면 안 됨");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_data_recovers_without_examples() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::env::set_var("TEMPO_DIR", &dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 정상 파일 → 켤 때 백업
        let good = Data { timers: vec![TimerDef::simple("백업", 60, "#5B8DEF")], ..Data::seed() };
        assert!(store::save(&good));
        let (d, note) = store::load();
        assert!(note.is_none() && d.timers.len() == 1);
        assert!(dir.join("data.json.bak").exists());
        // 깨짐 → 보관 + 백업에서 복구
        std::fs::write(store::data_path(), "{ 깨진").unwrap();
        let (d, note) = store::load();
        assert_eq!(d.timers.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), vec!["백업"]);
        assert!(note.unwrap().contains("복구"));
        assert!(std::fs::read_dir(&dir).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("data.broken-")));
        // 복구할 것도 없음 → 예시 타이머(Ctrl+Alt+F9 단축키) 없이 빈 데이터
        std::fs::write(store::data_path(), "{ 깨진").unwrap();
        let _ = std::fs::remove_file(dir.join("data.json.bak"));
        let (d, _) = store::load();
        assert!(d.timers.is_empty() && d.world.is_empty());
        // 주 파일이 없어도(깨진 파일 보관 뒤 복구본 저장 실패 · 저장 중 끊김) 백업 · 임시 파일에서 복구
        assert!(store::save(&good));
        let _ = store::load(); // 정상 → 백업 만듦
        std::fs::remove_file(store::data_path()).unwrap();
        let (d, note) = store::load();
        assert_eq!(d.timers.len(), 1, "백업에서 복구해야 함");
        assert!(note.unwrap().contains("data.json 없음"));
        std::fs::remove_file(dir.join("data.json.bak")).unwrap();
        std::fs::write(dir.join("data.json.tmp"), serde_json::to_string(&good).unwrap()).unwrap();
        let (d, _) = store::load();
        assert_eq!(d.timers.len(), 1, "임시 파일에서 복구해야 함");
        // 흔적은 있는데 읽을 복구본이 없음 → 예시 없이 빈 데이터 (처음 실행이 아님)
        std::fs::write(dir.join("data.json.tmp"), "{ 깨진").unwrap();
        let (d, _) = store::load();
        assert!(d.timers.is_empty());
        // 정말 처음 (아무 흔적 없음) → 예시
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (d, note) = store::load();
        assert!(!d.timers.is_empty() && note.unwrap().starts_with("first run"));
        // 저장 실패는 false (이름 바꾸기 자리에 폴더)
        let _ = std::fs::remove_file(store::data_path());
        std::fs::create_dir_all(store::data_path()).unwrap();
        assert!(!store::save(&good));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hooks_only_in_test_mode_and_close_only_their_window() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-testmode-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        std::env::remove_var("TEMPO_TEST");
        assert!(!store::test_mode(), "TEMPO_TEST 없으면 시험 모드 아님");
        std::env::set_var("TEMPO_TEST", "1");
        assert!(store::test_mode());
        // 실제 데이터 폴더를 가리키면 TEMPO_TEST=1 이어도 시험 모드 아님
        let real = std::path::PathBuf::from(std::env::var_os("APPDATA").unwrap()).join("Tempo");
        std::env::set_var("TEMPO_DIR", &real);
        assert!(!store::test_mode());
        std::env::set_var("TEMPO_DIR", format!("{}\\", real.display()).to_uppercase());
        assert!(!store::test_mode(), "대소문자 · 끝 역슬래시가 달라도 실제 폴더");
        std::env::remove_var("TEMPO_TEST");
        std::env::set_var("TEMPO_DIR", &dir);
        // 자동 닫기는 시험으로 연 그 창만 — 사람이 닫고 다시 연 창 · 다른 창은 그대로
        let core = Core::new(Data { timers: vec![], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        core.ensure_beds(2);
        let def = core.data().timers.iter().find(|t| t.bed.is_some()).cloned().unwrap();
        let mut st = crate::ui::beds::BedState::default();
        let g = st.test_open(&core, Some(&def));
        let reopened = st.test_open(&core, Some(&def)); // 사람이 닫고 다시 연 것과 같음 (새 창)
        assert_ne!(g, reopened);
        assert!(!st.test_close(g) && st.editing(), "옛 번호로는 새 창을 닫지 않음");
        assert!(st.test_close(reopened) && !st.editing());
        let p = st.test_open(&core, None);
        assert!(!st.test_close(reopened) && st.editing());
        assert!(st.test_close(p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_change_during_freeze_is_not_lost() {
        // 업데이트 교체 직전(freeze) 들어온 다른 PC 변경: 거절됐으면 받은 것으로 치지 않고(중계 · rev 소비 안 함),
        // 교체가 취소돼 풀리면 그때 적용
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-freeze-sync-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let t = TimerDef::simple("원격", 60, "#5B8DEF");
        let id = t.id;
        let core = Core::new(Data { timers: vec![t.clone()], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        let mut t2 = t.clone();
        t2.name = "원격 바뀜".into();
        let key = format!("t:{id}");
        let val = crate::sync::items(&Data { timers: vec![t2], ..Data::seed() })[&key].clone();
        let now = crate::sync::now_ms();
        let msg = serde_json::json!({ "t": "items", "now": now, "items": { key.clone(): { "r": now + 1000, "v": val } } });
        let name = |c: &Core| c.data().timers.iter().find(|x| x.id == id).map(|x| x.name.clone()).unwrap();
        core.freeze(true);
        let acc = crate::sync::on_items(&core, &msg);
        assert!(acc.is_empty(), "거절된 변경은 받은 것으로 치지 않음 (중계 안 함)");
        assert_eq!(name(&core), "원격");
        core.freeze(false); // 교체 취소 → 보류했던 변경 적용
        assert_eq!(name(&core), "원격 바뀜");
        // 같은 변경을 다시 받아도(재연결) 값은 그대로 (시각 보정 차이로 rev 만 맞출 수는 있음)
        let _ = crate::sync::on_items(&core, &msg);
        assert_eq!(name(&core), "원격 바뀜");
        // 교체가 이어지는 경우: 거절된 변경은 rev 를 소비하지 않았으므로 새 버전이 다시 연결할 때 받음
        let mut t3 = t.clone();
        t3.name = "교체 중 변경".into();
        let v3 = crate::sync::items(&Data { timers: vec![t3], ..Data::seed() })[&key].clone();
        let now = crate::sync::now_ms();
        let msg3 = serde_json::json!({ "t": "items", "now": now, "items": { key.clone(): { "r": now + 5000, "v": v3 } } });
        core.freeze(true);
        assert!(crate::sync::on_items(&core, &msg3).is_empty());
        let rev_after = crate::sync::local_rev(&key);
        assert!(rev_after < now + 5000, "거절된 변경의 rev 는 기록되지 않음");
        core.freeze(false);
        assert_eq!(name(&core), "교체 중 변경");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 테스트용: 타이머 하나 이름을 바꾼 원격 items 메시지 (rev = 지금 + bump)
    fn renamed_msg(t: &TimerDef, name: &str, bump: i64) -> serde_json::Value {
        let mut t2 = t.clone();
        t2.name = name.into();
        let key = format!("t:{}", t.id);
        let val = crate::sync::items(&Data { timers: vec![t2], ..Data::seed() })[&key].clone();
        let now = crate::sync::now_ms();
        serde_json::json!({ "t": "items", "now": now, "items": { key: { "r": now + bump, "v": val } } })
    }

    /// 다른 스레드에서 `name` 지점에 멈춘 동안 `during` 을 별도 스레드로 돌려, 최대 `wait` 동안 끝나는지 봄 → 끝났으면 true
    fn pause_and_race<'s>(
        s: &'s std::thread::Scope<'s, '_>,
        name: &'static str,
        paused: impl FnOnce() + Send + 's,
        during: impl FnOnce() + Send + 's,
    ) -> bool {
        use std::sync::mpsc::channel;
        use std::time::Duration;
        let (reached_tx, reached_rx) = channel::<()>();
        let (go_tx, go_rx) = channel::<()>();
        let a = s.spawn(move || {
            crate::sync::TEST_PAUSE.lock().unwrap().push((
                std::thread::current().id(),
                name,
                Box::new(move || {
                    reached_tx.send(()).unwrap();
                    let _ = go_rx.recv_timeout(Duration::from_secs(10));
                }),
            ));
            paused();
        });
        reached_rx.recv_timeout(Duration::from_secs(10)).expect("멈춤 지점에 와야 함");
        let (done_tx, done_rx) = channel::<()>();
        let b = s.spawn(move || {
            during();
            let _ = done_tx.send(());
        });
        // 직렬화돼 있으면 `during` 은 멈춘 쪽이 끝날 때까지 기다림 → 여기선 못 끝남
        let raced = done_rx.recv_timeout(Duration::from_millis(400)).is_ok();
        go_tx.send(()).unwrap();
        a.join().unwrap();
        b.join().unwrap();
        raced
    }

    #[test]
    fn late_hold_after_unfreeze_is_not_stranded() {
        // freeze 중 거절된 원격 변경을 보류 큐에 넣기 직전, 그사이 freeze 가 풀려 큐를 이미 비웠다면
        // 그 변경은 다음 freeze/해제까지 큐에 남아 적용 · 중계가 안 됨 → 큐 넣기 · freeze 확인 · 해제를 한 줄로
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-freeze-late-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let t = TimerDef::simple("원격", 60, "#5B8DEF");
        let id = t.id;
        let core = Core::new(Data { timers: vec![t.clone()], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        let name = |c: &Core| c.data().timers.iter().find(|x| x.id == id).map(|x| x.name.clone()).unwrap();
        let msg = renamed_msg(&t, "늦게 온 변경", 1000);
        core.freeze(true);
        std::thread::scope(|s| {
            let c = &core;
            let m = &msg;
            pause_and_race(s, "before_hold", move || { let _ = crate::sync::on_items(c, m); }, move || c.freeze(false));
        });
        assert_eq!(name(&core), "늦게 온 변경", "해제 뒤 늦게 보류된 변경도 바로 적용돼야 함");
        assert_eq!(crate::sync::held_len(), 0, "보류 큐에 남으면 안 됨");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn held_replay_and_new_receive_are_serialized() {
        // freeze 해제 때 보류분(옛 값)을 다시 적용하는 사이 새 원격 변경(새 값)이 동시에 처리되면,
        // 옛 값이 새 값을 덮고 rev 도 옛 것으로 되돌아갈 수 있음 → 보류분 재적용 · 신규 수신을 한 줄로
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-freeze-replay-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let t = TimerDef::simple("원격", 60, "#5B8DEF");
        let id = t.id;
        let key = format!("t:{id}");
        let core = Core::new(Data { timers: vec![t.clone()], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        let name = |c: &Core| c.data().timers.iter().find(|x| x.id == id).map(|x| x.name.clone()).unwrap();
        let old = renamed_msg(&t, "보류된 옛 값", 1000);
        let new = renamed_msg(&t, "새로 온 값", 60_000);
        core.freeze(true);
        assert!(crate::sync::on_items(&core, &old).is_empty(), "freeze 중 = 보류");
        std::thread::scope(|s| {
            let c = &core;
            let n = &new;
            pause_and_race(s, "compared", move || c.freeze(false), move || { let _ = crate::sync::on_items(c, n); });
        });
        assert_eq!(name(&core), "새로 온 값", "더 최근 변경이 이겨야 함");
        let new_rev = new["items"][&key]["r"].as_i64().unwrap();
        assert!(crate::sync::local_rev(&key) >= new_rev - 5_000, "rev 가 옛 값으로 되돌아가면 안 됨");
        assert_eq!(crate::sync::held_len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_shot_alarm_turns_off_even_during_freeze() {
        // 교체 직전(freeze) 일회성 알람이 울리면 「끔」은 막지 않음 — 막으면 교체가 취소된 뒤 다음 날 또 울림
        use chrono::Timelike;
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-freeze-alarm-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let due = Local::now() - chrono::Duration::minutes(2);
        let mut a = AlarmDef::new();
        a.hour = due.hour();
        a.minute = due.minute();
        a.days = [false; 7]; // 한 번만
        a.sound = "none".into();
        let aid = a.id;
        let core = Core::new(Data { timers: vec![], alarms: vec![a.clone()], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        {
            let mut art = core.alarm_rt.lock().unwrap();
            let r = art.entry(aid).or_default();
            r.next = alarm::next_fire(&a, due - chrono::Duration::minutes(1));
            r.sig = Some(alarm_sig(&a));
        }
        core.freeze(true);
        core.tick_alarms();
        assert!(core.rings().iter().any(|r| r.0 == RingKind::Alarm(aid)), "울림");
        core.freeze(false); // 알림이 울려 교체 취소
        assert!(!core.data().alarms.iter().find(|x| x.id == aid).unwrap().enabled, "일회성 알람은 꺼져 있어야 함");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tests_and_test_instances_bind_loopback_only() {
        // 0.0.0.0 에 열면 시험 exe 마다 방화벽 「액세스 허용」 창 — 시험은 127.0.0.1 만
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(store::bind_ip(), "127.0.0.1");
        assert!(store::loopback_only());
        assert_eq!(crate::sync::lan_ip().as_deref(), Some("127.0.0.1"), "내부망 주소 알아보기도 바깥 소켓을 열지 않음");
    }

    #[test]
    fn cards_can_be_reopened_while_running() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("tempo-cards-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let mut t = TimerDef::simple("라면", 180, "#5B8DEF");
        t.card = crate::model::CardMode::WhenActive;
        let mut off = TimerDef::simple("숨김", 180, "#5B8DEF");
        off.card = crate::model::CardMode::Off;
        let (id, oid) = (t.id, off.id);
        let core = Core::new(Data { timers: vec![t, off], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        let shown = |i: Id| {
            let d = core.data().timers.iter().find(|x| x.id == i).cloned().unwrap();
            crate::ui::card::shown(&core, &d, &core.view(i).unwrap())
        };
        core.cmd(id, Cmd::Start, "t");
        assert!(shown(id));
        // 진행 중 닫기 → 안 보임 → 다시 열기 → 보임
        core.hide_card(id);
        assert!(!shown(id));
        core.open_card(id);
        assert!(shown(id));
        // 카드 설정이 「끄기」여도 직접 열면 보임, 닫으면 안 보임, 트레이 「닫은 카드 다시 열기」
        assert!(!shown(oid));
        core.open_card(oid);
        assert!(shown(oid));
        core.hide_card(oid);
        core.hide_card(id);
        assert!(!shown(oid) && !shown(id));
        assert_eq!(core.reopen_closed_cards(), 2);
        assert!(shown(oid) && shown(id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkin_patient_and_vacate_rules() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 시험 데이터 폴더 (실제 %APPDATA%\Tempo 를 건드리지 않게)
        let dir = std::env::temp_dir().join(format!("tempo-bedtest-{}", std::process::id()));
        std::env::set_var("TEMPO_DIR", &dir);
        let core = Core::new(Data { timers: vec![], ..Data::seed() }, (0.0, 0.0, 1920.0, 1080.0), (0.0, 0.0, 1920.0, 1080.0));
        core.ensure_beds(3);
        let id = |no: u32| core.data().timers.iter().find(|t| t.bed.as_ref().map(|b| b.no) == Some(no)).map(|t| t.id).unwrap();
        let b = |no: u32| core.data().timers.iter().find(|t| t.bed.as_ref().map(|b| b.no) == Some(no)).and_then(|t| t.bed.clone()).unwrap();
        // 들어옴 → 이름만, 시작 안 함
        assert_eq!(core.bed_set_patient(id(1), "가", "10:02", "허리 약침", "t"), "set");
        assert_eq!((b(1).patient.as_str(), b(1).since.as_str()), ("가", "10:02"));
        assert_eq!(core.view(id(1)).unwrap().phase, Phase::Idle);
        assert_eq!(core.bed_set_patient(id(1), "가", "10:02", "허리 약침", "t"), "same");
        // 치료 중엔 다른 환자로 안 바뀜, 나가도 안 비움
        let steps = vec![crate::model::Step { name: "침".into(), secs: 900, sound: "none".into() }];
        core.bed_start(id(1), "침 15분", steps, "가", "t");
        assert_eq!(core.bed_set_patient(id(1), "나", "10:20", "", "t"), "busy");
        assert_eq!(core.bed_vacate(id(1), "가", "t"), "treating");
        assert_eq!(b(1).patient, "가");
        // 시작 전에 나감 → 비움
        core.bed_set_patient(id(2), "다", "10:05", "", "t");
        assert_eq!(core.bed_vacate(id(2), "다", "t"), "cleared");
        assert!(b(2).patient.is_empty() && b(2).since.is_empty());
        // 다른 환자 이름으로 나감 신호 → 그대로
        core.bed_set_patient(id(3), "라", "10:06", "", "t");
        assert_eq!(core.bed_vacate(id(3), "마", "t"), "other patient");
        assert_eq!(b(3).patient, "라");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
