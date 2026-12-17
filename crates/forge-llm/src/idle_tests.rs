use super::*;

const NOON: u16 = 12 * 60;
const NIGHT: u16 = 23 * 60;
const MIDNIGHT_PLUS_1H: u16 = 60;

fn obs(minute: u16) -> Observation {
    Observation {
        paused: false,
        waiting: 0,
        running: 0,
        last_other_end: None,
        kanflow: Kanflow::Idle,
        minute_of_day: minute,
        day: 100,
    }
}

fn answered(secs: u64, total_secs: u64, tokens: u32, eval_secs: u64) -> CallOutcome {
    CallOutcome::Answered {
        elapsed: Duration::from_secs(secs),
        timing: Some(ReplyTiming {
            total: Duration::from_secs(total_secs),
            eval: Duration::from_secs(eval_secs),
            eval_count: tokens,
        }),
    }
}

fn hold(r: Result<(), (Hold, Duration)>) -> Hold {
    r.expect_err("held").0
}

#[test]
fn an_idle_gpu_lets_a_call_start() {
    let g = IdleGate::new(IdleConfig::default());
    assert_eq!(g.check(&obs(NOON), Instant::now()), Ok(()));
}

#[test]
fn starts_only_with_an_empty_queue() {
    let g = IdleGate::new(IdleConfig::default());
    let now = Instant::now();
    let mut o = obs(NOON);
    o.waiting = 1;
    assert_eq!(hold(g.check(&o, now)), Hold::QueueBusy);
    o.waiting = 0;
    o.running = 1;
    assert_eq!(hold(g.check(&o, now)), Hold::QueueBusy);
    o.running = 0;
    o.paused = true;
    assert_eq!(hold(g.check(&o, now)), Hold::Paused);
}

#[test]
fn kanflow_busy_or_unknown_holds_daytime_idle() {
    let g = IdleGate::new(IdleConfig::default());
    let now = Instant::now();
    let mut o = obs(NOON);
    o.kanflow = Kanflow::Busy;
    assert_eq!(hold(g.check(&o, now)), Hold::KanflowBusy);
    for unknown in [Kanflow::Unreachable, Kanflow::NoGate] {
        o.kanflow = unknown;
        o.minute_of_day = NOON;
        let (why, wait) = g.check(&o, now).expect_err("day");
        assert_eq!(why, Hold::DaytimeWithoutGate);
        assert!(wait <= Duration::from_secs(15 * 60));
        // At night the unknown gate does not hold (plan 23 Q5).
        o.minute_of_day = 21 * 60;
        assert_eq!(g.check(&o, now), Ok(()));
        o.minute_of_day = MIDNIGHT_PLUS_1H;
        assert_eq!(g.check(&o, now), Ok(()));
        o.minute_of_day = 7 * 60;
        assert_eq!(hold(g.check(&o, now)), Hold::DaytimeWithoutGate);
    }
    // Busy holds at night too.
    o.kanflow = Kanflow::Busy;
    o.minute_of_day = 22 * 60;
    assert_eq!(hold(g.check(&o, now)), Hold::KanflowBusy);
}

fn daytime_cfg() -> IdleConfig {
    IdleConfig {
        daytime_without_gate: true,
        ..IdleConfig::default()
    }
}

#[test]
fn daytime_without_gate_lets_a_server_with_no_gate_run_by_day() {
    let now = Instant::now();
    let with = IdleGate::new(daytime_cfg());
    let without = IdleGate::new(IdleConfig::default());
    let mut o = obs(NOON);
    o.kanflow = Kanflow::NoGate;
    assert_eq!(with.check(&o, now), Ok(()));
    assert_eq!(hold(without.check(&o, now)), Hold::DaytimeWithoutGate);
}

/// Review: a configured gate that cannot be reached is no evidence the
/// shared GPU is free, so the flag does not relax it by day; by night it
/// runs as before.
#[test]
fn daytime_without_gate_still_holds_an_unreachable_gate_by_day_only() {
    let now = Instant::now();
    let with = IdleGate::new(daytime_cfg());
    let mut o = obs(NOON);
    o.kanflow = Kanflow::Unreachable;
    assert_eq!(hold(with.check(&o, now)), Hold::DaytimeWithoutGate);
    let mut n = obs(NIGHT);
    n.kanflow = Kanflow::Unreachable;
    assert_eq!(with.check(&n, now), Ok(()));
    n.kanflow = Kanflow::NoGate;
    assert_eq!(with.check(&n, now), Ok(()));
}

#[test]
fn daytime_without_gate_keeps_every_other_hold() {
    let now = Instant::now();
    let g = IdleGate::new(daytime_cfg());
    let mut o = obs(NOON);
    // A Kanflow that does have a gate and says busy still holds.
    o.kanflow = Kanflow::Busy;
    assert_eq!(hold(g.check(&o, now)), Hold::KanflowBusy);
    o.kanflow = Kanflow::NoGate;
    o.waiting = 1;
    assert_eq!(hold(g.check(&o, now)), Hold::QueueBusy);
    o.waiting = 0;
    o.last_other_end = Some(now);
    assert_eq!(hold(g.check(&o, now)), Hold::Quiet);
    o.last_other_end = None;
    // The day's duty cap: 10 s of work at 15 % rests ≈ 56.7 s.
    let mut g = IdleGate::new(daytime_cfg());
    g.record(answered(10, 10, 100, 8), now, false, 100);
    assert_eq!(hold(g.check(&o, now)), Hold::Duty);
    assert_eq!(g.check(&o, now + Duration::from_secs(57)), Ok(()));
    // The daily budget.
    let mut g = IdleGate::new(IdleConfig {
        daily_budget: Duration::from_secs(5),
        duty_day_percent: 100,
        ..daytime_cfg()
    });
    g.record(answered(10, 10, 100, 8), now, false, 100);
    assert_eq!(hold(g.check(&o, now)), Hold::Budget);
}

#[test]
fn the_quiet_period_follows_other_inference() {
    let g = IdleGate::new(IdleConfig::default());
    let t0 = Instant::now();
    let mut o = obs(NOON);
    o.last_other_end = Some(t0);
    let (why, wait) = g
        .check(&o, t0 + Duration::from_secs(30))
        .expect_err("quiet");
    assert_eq!(why, Hold::Quiet);
    assert_eq!(wait, Duration::from_secs(90));
    assert_eq!(g.check(&o, t0 + Duration::from_secs(120)), Ok(()));
}

#[test]
fn the_duty_cycle_rests_after_each_call() {
    let mut g = IdleGate::new(IdleConfig::default());
    let t0 = Instant::now();
    // 15 % by day: 10 s of work → 10 × (100/15 − 1) ≈ 56.7 s of rest.
    g.record(answered(10, 10, 100, 8), t0, false, 100);
    let (why, wait) = g.check(&obs(NOON), t0).expect_err("rest");
    assert_eq!(why, Hold::Duty);
    assert!(
        wait > Duration::from_secs(56) && wait < Duration::from_secs(57),
        "{wait:?}"
    );
    assert_eq!(g.check(&obs(NOON), t0 + Duration::from_secs(57)), Ok(()));
    // 50 % at night: the rest equals the work.
    let mut g = IdleGate::new(IdleConfig::default());
    g.record(answered(10, 10, 100, 8), t0, true, 100);
    let (_, wait) = g.check(&obs(22 * 60), t0).expect_err("rest");
    assert_eq!(wait, Duration::from_secs(10));
}

#[test]
fn the_daily_budget_stops_idle_work_until_the_next_day() {
    let cfg = IdleConfig {
        daily_budget: Duration::from_secs(30),
        duty_day_percent: 100,
        ..IdleConfig::default()
    };
    let mut g = IdleGate::new(cfg);
    let t0 = Instant::now();
    g.record(answered(20, 20, 100, 10), t0, false, 100);
    assert_eq!(g.check(&obs(NOON), t0), Ok(()));
    g.record(answered(15, 15, 100, 10), t0, false, 100);
    assert_eq!(g.used_on(100), Duration::from_secs(35));
    assert_eq!(hold(g.check(&obs(NOON), t0)), Hold::Budget);
    let mut tomorrow = obs(NOON);
    tomorrow.day = 101;
    assert_eq!(g.check(&tomorrow, t0), Ok(()));
    assert_eq!(g.used_on(101), Duration::ZERO);
}

#[test]
fn an_ollama_side_wait_backs_off_as_someone_else_uses_the_gpu() {
    let cfg = IdleConfig {
        duty_day_percent: 100,
        ..IdleConfig::default()
    };
    let mut g = IdleGate::new(cfg);
    let t0 = Instant::now();
    // We waited 6 s, Ollama worked 3 s: 3 s outside the model.
    g.record(answered(6, 3, 100, 2), t0, false, 100);
    let (why, wait) = g.check(&obs(NOON), t0).expect_err("contended");
    assert_eq!(why, Hold::GpuContended);
    assert_eq!(wait, Duration::from_secs(60));
    // Again: doubled.
    let t1 = t0 + Duration::from_secs(61);
    g.record(answered(6, 3, 100, 2), t1, false, 100);
    assert_eq!(
        g.check(&obs(NOON), t1).expect_err("again").1,
        Duration::from_secs(120)
    );
    // A clean call clears it.
    let t2 = t1 + Duration::from_secs(121);
    g.record(answered(3, 3, 100, 2), t2, false, 100);
    assert_eq!(g.check(&obs(NOON), t2), Ok(()));
}

#[test]
fn a_slow_generation_backs_off_against_the_baseline() {
    let cfg = IdleConfig {
        duty_day_percent: 100,
        ..IdleConfig::default()
    };
    let mut g = IdleGate::new(cfg).with_baseline(40.0);
    let t0 = Instant::now();
    // 20 tok/s < 40 / 1.6 = 25: contended.
    g.record(answered(5, 5, 100, 5), t0, false, 100);
    assert_eq!(hold(g.check(&obs(NOON), t0)), Hold::GpuContended);
    // 30 tok/s ≥ 25: fine, and the baseline stays the best seen.
    let mut g = IdleGate::new(IdleConfig {
        duty_day_percent: 100,
        ..IdleConfig::default()
    })
    .with_baseline(40.0);
    g.record(answered(4, 4, 120, 4), t0, false, 100);
    assert_eq!(g.check(&obs(NOON), t0), Ok(()));
    assert_eq!(g.baseline(), Some(40.0));
}

#[test]
fn timeouts_back_off_exponentially_up_to_thirty_minutes() {
    let cfg = IdleConfig {
        duty_day_percent: 100,
        ..IdleConfig::default()
    };
    let mut g = IdleGate::new(cfg);
    let mut now = Instant::now();
    let mut waits = Vec::new();
    for _ in 0..8 {
        g.record(
            CallOutcome::TimedOut {
                elapsed: Duration::from_secs(60),
            },
            now,
            false,
            100,
        );
        let (why, wait) = g.check(&obs(NOON), now).expect_err("backoff");
        assert_eq!(why, Hold::Backoff);
        waits.push(wait.as_secs());
        now += wait;
    }
    assert_eq!(waits, vec![60, 120, 240, 480, 960, 1800, 1800, 1800]);
}

#[test]
fn the_model_must_be_resident_with_the_pinned_digest_and_context() {
    let model = ModelRef::parse(&format!("qwen3:27b@sha256:{}", "a".repeat(64))).expect("model");
    let good = Resident {
        digest: Some("a".repeat(64)),
        context_length: Some(8192),
    };
    assert_eq!(check_resident(Some(&good), &model, 8192), Ok(()));
    assert_eq!(
        check_resident(None, &model, 8192).expect_err("absent").0,
        Hold::ModelNotLoaded
    );
    let other = Resident {
        digest: Some("b".repeat(64)),
        ..good.clone()
    };
    assert!(check_resident(Some(&other), &model, 8192).is_err());
    // Another context would make Ollama reload the model.
    assert!(check_resident(Some(&good), &model, 4096).is_err());
    let no_digest = Resident {
        digest: None,
        ..good
    };
    assert!(check_resident(Some(&no_digest), &model, 8192).is_err());
}

#[test]
fn the_night_window_wraps_midnight() {
    let cfg = IdleConfig::default();
    assert!(cfg.is_night(20 * 60));
    assert!(cfg.is_night(23 * 60 + 59));
    assert!(cfg.is_night(0));
    assert!(cfg.is_night(6 * 60 + 59));
    assert!(!cfg.is_night(7 * 60));
    assert!(!cfg.is_night(NOON));
    let day_window = IdleConfig {
        night_start_min: 60,
        night_end_min: 120,
        ..IdleConfig::default()
    };
    assert!(day_window.is_night(90));
    assert!(!day_window.is_night(121));
}
