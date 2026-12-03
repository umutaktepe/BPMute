mod common;

use bpmute::config::{DetectionAdvancedConfig, DetectionConfig, Sensitivity};
use bpmute::sleep_engine::{
    CalibrationMaturity, CalibrationPriors, ContactStatus, DesktopActivity, DesktopActivityKind,
    DetectorState, EngineConfig, EngineEvent, EngineOutput, Epoch, GapTier, GraceAbortReason,
    GraceOutcome, GraceResult, HrPacket, SessionEndReason, SettleControlError,
    SettlingControlAction, SleepEngine, StreamDisconnectReason, StreamDisconnected, StreamState,
    StreamStatus, WearableFloor,
};

fn default_engine() -> SleepEngine {
    SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor::default(),
    })
}

#[test]
fn slice1_stage1_bounds_contact_gate_and_coverage_freeze() {
    let mut engine = default_engine();
    assert_eq!(engine.state(), DetectorState::Idle);
    assert_eq!(engine.current_session_index(), None);

    // Start streaming explicitly.
    let out = engine.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(engine.state(), DetectorState::Warmup);
    assert_eq!(engine.current_session_index(), Some(1));
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 1,
            ts_ms: 0
        }
    )));

    // First 15 s epoch: 10 valid packets at 68 bpm + 5 rejected packets (BPM==0, out-of-bounds, NoContact)
    // Valid coverage = 10 / 15 = 0.667 < 0.80 => accumulators_frozen = true.
    let mut epoch1 = None;
    for sec in 1..=15_i64 {
        let ts_ms = sec * 1000;
        let pkt = match sec {
            3 => HrPacket {
                ts_ms,
                bpm: 0.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
            6 => HrPacket {
                ts_ms,
                bpm: 25.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
            9 => HrPacket {
                ts_ms,
                bpm: 215.0,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
            12 => HrPacket {
                ts_ms,
                bpm: 68.0,
                rr_ms: vec![],
                contact_status: ContactStatus::NoContact,
            },
            14 => HrPacket {
                ts_ms,
                bpm: f64::NAN,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            },
            _ => HrPacket {
                ts_ms,
                bpm: 68.0,
                rr_ms: vec![880.0],
                contact_status: ContactStatus::Contact,
            },
        };
        for o in engine.handle_event(EngineEvent::HrPacket(pkt)) {
            if let EngineOutput::EpochEmitted(ep) = o {
                epoch1 = Some(ep);
            }
        }
    }

    let ep1 = epoch1.expect("first 15 s epoch should be emitted");
    assert!(
        ep1.coverage < 0.80,
        "expected coverage < 0.80, got {}",
        ep1.coverage
    );
    assert!(
        ep1.accumulators_frozen,
        "expected accumulators frozen on low coverage"
    );
    assert!(
        (ep1.features.hr_bpm_60s - 68.0).abs() < 1e-6,
        "rejected BPM spikes/zeros must not enter hr_bpm_60s: got {}",
        ep1.features.hr_bpm_60s
    );

    // Second 15 s epoch: 15 valid packets at 68 bpm with valid RR (plus one out-of-bounds RR ignored/corrected)
    // Coverage = 1.0 >= 0.80 => accumulators_frozen = false.
    let mut epoch2 = None;
    for sec in 16..=30_i64 {
        let ts_ms = sec * 1000;
        let rr_ms = if sec == 20 {
            vec![250.0, 882.0] // 250 ms < 300 ms must be rejected by Stage 1 RR bounds
        } else {
            vec![880.0 + ((sec % 3) as f64) * 5.0]
        };
        for o in engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms,
            bpm: 68.0,
            rr_ms,
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                epoch2 = Some(ep);
            }
        }
    }

    let ep2 = epoch2.expect("second 15 s epoch should be emitted");
    assert!(
        ep2.coverage >= 0.80,
        "expected coverage >= 0.80, got {}",
        ep2.coverage
    );
    assert!(!ep2.accumulators_frozen);
    assert!(
        ep2.rr_artifact_frac > 0.0,
        "out-of-bounds RR should register as artifact"
    );
}

#[test]
fn slice2_hampel_filter_lt_rr_sqi_and_mode_aware_flatlines() {
    // 1) Causal 25 s Hampel filter rejects transient motion spike (145 bpm) while preserving
    // legitimate integer-quantized descent.
    let mut engine = default_engine();
    let mut last_ep = None;
    for sec in 1..=30_i64 {
        let bpm = if sec == 25 { 145.0 } else { 66.0 };
        for o in engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                last_ep = Some(ep);
            }
        }
    }
    let ep_spike = last_ep.expect("epoch emitted");
    assert!(
        (ep_spike.features.hr_bpm_60s - 66.0).abs() < 0.05,
        "Hampel filter should replace 145 bpm spike with ~66 bpm, got {}",
        ep_spike.features.hr_bpm_60s
    );

    // 2) Lipponen-Tarvainen RR cleaning and > 5% 60 s SQI gate.
    let mut engine_rr = default_engine();
    let mut epochs_rr = Vec::new();
    // 120 s clean RR with gentle RSA oscillation (period 6 s -> ~900 +/- 25 ms), then 60 s with
    // >5% ectopic/extra RR artifacts (6 artifacts in 60 beats = 10%).
    for sec in 1..=180_i64 {
        let phase = (sec as f64) * std::f64::consts::TAU / 6.0;
        let clean_rr = 900.0 + 25.0 * phase.sin();
        let rr = if sec > 120 && sec % 10 == 0 {
            420.0 // extra/ectopic spike < 0.65 * 900
        } else {
            clean_rr
        };
        for o in engine_rr.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 66.0,
            rr_ms: vec![rr],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                epochs_rr.push(ep);
            }
        }
    }
    let clean_ep = epochs_rr
        .iter()
        .find(|e| e.ts_ms >= 120_000)
        .expect("epoch at ~120 s");
    assert!(clean_ep.hrv_valid, "clean RR should enable HRV features");
    assert!(clean_ep.features.ln_rmssd_60s.is_some());
    assert!(clean_ep.features.rmssd_sdnn_120s.is_some());

    let noisy_ep = epochs_rr.last().expect("final noisy epoch");
    assert!(
        noisy_ep.rr_artifact_frac > 0.05,
        "expected > 5% corrected RR beats, got {}",
        noisy_ep.rr_artifact_frac
    );
    assert!(!noisy_ep.hrv_valid, "HRV must gate off when corrected > 5%");
    assert!(noisy_ep.features.ln_rmssd_60s.is_none());
    assert!(noisy_ep.features.rmssd_sdnn_120s.is_none());

    // 3) Mode-aware flatline detection & Wearable R_var floor:
    // BPM-only 60 s plateau must NOT flag flatline, and R_var >= wearable_floor; 130 s flags stale.
    let mut engine_bpm_only = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor { hr_var_floor: 0.30 },
    });
    let mut epochs_bpm_only = Vec::new();
    for sec in 1..=150_i64 {
        for o in engine_bpm_only.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 58.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                epochs_bpm_only.push(ep);
            }
        }
    }
    let ep_60 = epochs_bpm_only
        .iter()
        .find(|e| e.ts_ms >= 60_000)
        .expect("60 s epoch");
    assert!(
        !ep_60.flatline_stale && !ep_60.accumulators_frozen,
        "60 s integer BPM-only plateau must not trigger flatline"
    );
    assert!(
        ep_60.features.r_var_120s >= 0.30,
        "R_var must respect per-Wearable floor 0.30, got {}",
        ep_60.features.r_var_120s
    );
    let ep_135 = epochs_bpm_only
        .iter()
        .find(|e| e.ts_ms >= 135_000)
        .expect("135 s epoch");
    assert!(
        ep_135.flatline_stale,
        "130+ s BPM-only flatline must flag stale"
    );
    assert!(ep_135.accumulators_frozen);

    // BPM+RR: 35 s identical BPM with varying RR is NOT flatline; 35 s frozen RR IS flatline.
    let mut engine_rr_varying = default_engine();
    let mut last_varying = None;
    for sec in 1..=45_i64 {
        let rr = if sec % 2 == 0 { 1020.0 } else { 1045.0 };
        for o in engine_rr_varying.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 58.0,
            rr_ms: vec![rr],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                last_varying = Some(ep);
            }
        }
    }
    assert!(!last_varying.unwrap().flatline_stale);

    let mut engine_rr_frozen = default_engine();
    let mut last_frozen = None;
    for sec in 1..=45_i64 {
        for o in engine_rr_frozen.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 58.0,
            rr_ms: vec![1034.0],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                last_frozen = Some(ep);
            }
        }
    }
    let frozen_ep = last_frozen.unwrap();
    assert!(frozen_ep.flatline_stale);
    assert!(frozen_ep.accumulators_frozen);
}

#[test]
fn slice3_warmup_durations_hmm_baseline_freeze_and_hrv_marginalization() {
    // 1) Warmup duration: ColdStart requires 32 clean epochs (8 min), Calibrated requires 20 (5 min).
    let mut cold = default_engine();
    cold.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut cold_epochs = Vec::new();
    for sec in 1..=500_i64 {
        let bpm = 68.0 + ((sec % 5) as f64 - 2.0) * 0.8;
        for o in cold.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                cold_epochs.push(ep);
            }
        }
    }
    assert_eq!(cold_epochs[30].state, DetectorState::Warmup);
    assert_eq!(cold_epochs[31].state, DetectorState::Monitoring);

    let mut cal = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors {
            maturity: CalibrationMaturity::Calibrated,
            mu_wake: Some(68.0),
            wake_median: None,
            sigma_wake: Some(2.2),
            mu_sleep: Some(60.0),
            delta_hr_onset: Some(-5.5),
            mu_ln_rmssd_sleep: Some(3.7),
            tau_p_sleep_offset: 0.0,
            dwell_adjust_sec: 0,
            wake_mad_s: Some(2.5),
        },
        wearable_floor: WearableFloor::default(),
    });
    cal.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut cal_epochs = Vec::new();
    for sec in 1..=320_i64 {
        let bpm = 68.0 + ((sec % 5) as f64 - 2.0) * 0.8;
        for o in cal.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                cal_epochs.push(ep);
            }
        }
    }
    assert_eq!(cal_epochs[18].state, DetectorState::Warmup);
    assert_eq!(cal_epochs[19].state, DetectorState::Monitoring);

    // 2) ActiveWake spike (> +15%) excluded from Quiet-Wake Baseline, then slow N1->N2 descent
    // freezes baseline immediately when P(SleepNREM) >= 0.30, and mid-transition RR dropout
    // produces |ΔP| <= 0.15 single-epoch jump.
    let mut engine = default_engine();
    engine.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut epochs: Vec<Epoch> = Vec::new();

    for sec in 1..=1800_i64 {
        let (bpm, rr) = if sec <= 600 {
            // Calm wake around 68 bpm with waking RSA + natural sigh variance (~2.1 bpm SD)
            let wave = 2.8 * (sec as f64 * 0.11).sin() + 1.2 * (sec as f64 * 0.31).cos();
            let base = 68.0 + wave;
            let rr_val = 60_000.0 / base + 12.0 * (sec as f64 * 1.5).sin();
            (base, vec![rr_val])
        } else if sec <= 720 {
            // ActiveWake spike > +15% (84 bpm)
            let base = 84.0 + 3.0 * (sec as f64 * 0.25).sin();
            (base, vec![60_000.0 / base])
        } else if sec <= 900 {
            // Back to calm wake 68 bpm
            let base = 68.0 + 2.6 * (sec as f64 * 0.13).sin();
            let rr_val = 60_000.0 / base + 12.0 * (sec as f64 * 1.5).sin();
            (base, vec![rr_val])
        } else {
            // Slow N1 -> N2 descent (-0.5 bpm/min down to 60 bpm, low variance)
            let mins = (sec - 900) as f64 / 60.0;
            let base = (68.0 - 0.55 * mins).max(60.0) + 0.4 * (sec as f64 * 0.4).sin();
            let rr_val = if sec >= 1320 && sec % 4 == 0 {
                // Mid-transition >5% RR artifact burst forcing HRV marginalization
                390.0
            } else {
                60_000.0 / base + 24.0 * (sec as f64 * 1.5).sin()
            };
            (base, vec![rr_val])
        };

        for o in engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: rr,
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                epochs.push(ep);
            }
        }
    }

    let post_spike_ep = epochs.iter().find(|e| e.ts_ms == 840_000).unwrap();
    assert!(
        (post_spike_ep.baseline_mu_hr - 68.0).abs() < 1.5,
        "ActiveWake 84 bpm spike must be excluded from Quiet-Wake Baseline, got {}",
        post_spike_ep.baseline_mu_hr
    );
    assert!(post_spike_ep.p_sleep < 0.30);

    let first_freeze_idx = epochs
        .iter()
        .position(|e| e.ts_ms > 900_000 && e.p_sleep >= 0.30)
        .expect("slow sleep descent must reach P(SleepNREM) >= 0.30");
    let frozen_mu = epochs[first_freeze_idx].baseline_mu_hr;
    assert!(epochs[first_freeze_idx].baseline_frozen);
    let later_ep = epochs.last().unwrap();
    assert!(
        (later_ep.baseline_mu_hr - frozen_mu).abs() < 0.25,
        "frozen Quiet-Wake Baseline must not chase N1 descent: froze at {frozen_mu}, later {}",
        later_ep.baseline_mu_hr
    );
    assert!(
        later_ep.p_sleep >= 0.85,
        "expected sleep onset P >= 0.85, got {}",
        later_ep.p_sleep
    );

    // Check marginalization discontinuity when RR drops out around sec 1320 (hrv_valid true -> false)
    for w in epochs.windows(2) {
        if w[0].hrv_valid && !w[1].hrv_valid {
            let jump = (w[1].p_sleep - w[0].p_sleep).abs();
            assert!(
                jump <= 0.15,
                "HRV marginalization single-epoch jump |ΔP| = {jump:.3} exceeded 0.15 ({} -> {})",
                w[0].p_sleep,
                w[1].p_sleep
            );
        }
    }
}

fn push_calm_wake(
    engine: &mut SleepEngine,
    start_sec: i64,
    end_sec: i64,
    base_bpm: f64,
    with_rr: bool,
) -> Vec<EngineOutput> {
    let mut out = Vec::new();
    for sec in start_sec..=end_sec {
        let wave = 2.6 * (sec as f64 * 0.11).sin() + 1.1 * (sec as f64 * 0.31).cos();
        let bpm = base_bpm + wave;
        let rr_ms = if with_rr {
            vec![60_000.0 / bpm + 14.0 * (sec as f64 * 1.5).sin()]
        } else {
            vec![]
        };
        out.extend(engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms,
            contact_status: ContactStatus::Contact,
        })));
    }
    out
}

fn push_sleep(
    engine: &mut SleepEngine,
    start_sec: i64,
    end_sec: i64,
    wake_bpm: f64,
    sleep_bpm: f64,
    with_rr: bool,
) -> Vec<EngineOutput> {
    let mut out = Vec::new();
    for sec in start_sec..=end_sec {
        let mins = (sec - start_sec) as f64 / 60.0;
        let target = (wake_bpm - 0.8 * mins).max(sleep_bpm);
        let bpm = target + 0.35 * (sec as f64 * 0.4).sin();
        let rr_ms = if with_rr {
            vec![60_000.0 / bpm + 26.0 * (sec as f64 * 1.5).sin()]
        } else {
            vec![]
        };
        out.extend(engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms,
            contact_status: ContactStatus::Contact,
        })));
    }
    out
}

fn push_sleep_until_state(
    engine: &mut SleepEngine,
    start_sec: i64,
    max_end_sec: i64,
    wake_bpm: f64,
    sleep_bpm: f64,
    with_rr: bool,
    target_state: DetectorState,
) -> (Vec<EngineOutput>, i64) {
    let mut out = Vec::new();
    for sec in start_sec..=max_end_sec {
        let mins = (sec - start_sec) as f64 / 60.0;
        let target = (wake_bpm - 0.8 * mins).max(sleep_bpm);
        let bpm = target + 0.35 * (sec as f64 * 0.4).sin();
        let rr_ms = if with_rr {
            vec![60_000.0 / bpm + 26.0 * (sec as f64 * 1.5).sin()]
        } else {
            vec![]
        };
        out.extend(engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms,
            contact_status: ContactStatus::Contact,
        })));
        if engine.state() == target_state {
            return (out, sec);
        }
    }
    (out, max_end_sec)
}

fn confirmed_ts(outputs: &[EngineOutput]) -> Option<i64> {
    outputs.iter().find_map(|o| match o {
        EngineOutput::StateChanged {
            ts_ms,
            to: DetectorState::Confirmed,
            ..
        } => Some(*ts_ms),
        _ => None,
    })
}

#[test]
fn slice4_presets_dwell_grace_outcomes_cooldown_and_anomalous_detection() {
    // 1) Preset latency ordering: Responsive < Balanced < Conservative, plus advanced override
    let run_preset = |sensitivity: Sensitivity, advanced: Option<DetectionAdvancedConfig>| -> i64 {
        let mut eng = SleepEngine::new(EngineConfig {
            detection: DetectionConfig {
                sensitivity,
                advanced,
                ..DetectionConfig::default()
            },
            priors: CalibrationPriors::cold_start(),
            wearable_floor: WearableFloor::default(),
        });
        eng.handle_event(EngineEvent::StreamState(StreamState {
            ts_ms: 0,
            status: StreamStatus::Streaming,
        }));
        let mut all = push_calm_wake(&mut eng, 1, 600, 68.0, true);
        let (slp, _) = push_sleep_until_state(
            &mut eng,
            601,
            1800,
            68.0,
            60.0,
            true,
            DetectorState::Confirmed,
        );
        all.extend(slp);
        confirmed_ts(&all).expect("preset must reach Confirmed")
    };

    let t_resp = run_preset(Sensitivity::Responsive, None);
    let t_bal = run_preset(Sensitivity::Balanced, None);
    let t_cons = run_preset(Sensitivity::Conservative, None);
    assert!(
        t_resp < t_bal && t_bal < t_cons,
        "expected Responsive ({t_resp}) < Balanced ({t_bal}) < Conservative ({t_cons})"
    );
    let t_adv = run_preset(
        Sensitivity::Balanced,
        Some(DetectionAdvancedConfig {
            p_sleep_threshold: Some(0.75),
            dwell_bpm_rr_sec: Some(60),
            dwell_bpm_only_sec: Some(120),
        }),
    );
    assert!(
        t_adv < t_bal,
        "advanced 60 s dwell ({t_adv}) should confirm faster than Balanced ({t_bal})"
    );

    // 2) Cancel cooldown (15 min), FP cap (max 1 per session), Snooze (0 FP), and Arousal abort (0 FP)
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut out = push_calm_wake(&mut eng, 1, 600, 68.0, true);
    let (slp1, t_conf_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Confirmed,
    );
    out.extend(slp1);
    let t_conf = confirmed_ts(&out).expect("first Confirmed");
    assert_eq!(eng.state(), DetectorState::Confirmed);

    // Cancel #1 -> Monitoring + 15 min cooldown + counted FP
    let cancel_ts = t_conf + 5_000;
    let cancel_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: cancel_ts,
        outcome: GraceResult::Cancelled,
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        cancel_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { counted: true, .. }))
    );

    // Keep low HR during cooldown (15 min = 900 s): must NOT enter Candidate before cooldown ends!
    let cd_start_sec = t_conf_sec + 6;
    let cd_end_sec = (cancel_ts / 1000) + 890;
    let during_cd = push_sleep(&mut eng, cd_start_sec, cd_end_sec, 60.0, 60.0, true);
    assert!(
        !during_cd.iter().any(|o| matches!(
            o,
            EngineOutput::StateChanged {
                to: DetectorState::Candidate | DetectorState::Confirmed,
                ..
            }
        )),
        "must suppress Candidate during 15 min post-cancel cooldown"
    );

    // After cooldown expires and user falls back asleep, Confirmed can trigger again.
    // Cancelling a second time in the SAME session must emit counted: false (max 1 FP/session).
    let mut wake_then_sleep =
        push_calm_wake(&mut eng, cd_end_sec + 1, cd_end_sec + 400, 68.0, true);
    let (slp2, _) = push_sleep_until_state(
        &mut eng,
        cd_end_sec + 401,
        cd_end_sec + 1600,
        68.0,
        59.0,
        true,
        DetectorState::Confirmed,
    );
    wake_then_sleep.extend(slp2);
    let t_conf2 = confirmed_ts(&wake_then_sleep).expect("second Confirmed after cooldown");
    let cancel2_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: t_conf2 + 5_000,
        outcome: GraceResult::Cancelled,
    }));
    assert!(cancel2_out.iter().any(|o| matches!(
        o,
        EngineOutput::FalsePositiveRecorded { counted: false, .. }
    )));

    // Snooze emits zero FP
    let mut eng_snooze = default_engine();
    eng_snooze.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_snooze, 1, 600, 68.0, true);
    let (out_s, _) = push_sleep_until_state(
        &mut eng_snooze,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Confirmed,
    );
    let tc = confirmed_ts(&out_s).expect("Confirmed before snooze");
    let snooze_out = eng_snooze.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: tc + 5_000,
        outcome: GraceResult::Snoozed { duration_sec: 1800 },
    }));
    assert_eq!(eng_snooze.state(), DetectorState::Monitoring);
    assert!(
        !snooze_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { .. }))
    );

    // Confirmed physiological arousal (P(SleepNREM) < 0.50 for 2 consecutive epochs) emits GraceAbortRequested
    let mut eng_arousal = default_engine();
    eng_arousal.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_arousal, 1, 600, 68.0, true);
    let (_, t_arousal_conf_sec) = push_sleep_until_state(
        &mut eng_arousal,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(eng_arousal.state(), DetectorState::Confirmed);
    let arousal_out = push_calm_wake(
        &mut eng_arousal,
        t_arousal_conf_sec + 1,
        t_arousal_conf_sec + 300,
        82.0,
        true,
    );
    assert!(arousal_out.iter().any(|o| matches!(
        o,
        EngineOutput::GraceAbortRequested {
            reason: GraceAbortReason::PhysiologicalArousal,
            ..
        }
    )));
    assert!(
        !arousal_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { .. }))
    );

    // 3) Anomalous Session (> 2.5 S warmup deviation) runs relative-only and still detects sleep
    let mut eng_anom = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors {
            maturity: CalibrationMaturity::Calibrated,
            mu_wake: Some(62.0),
            wake_median: None,
            sigma_wake: Some(2.2),
            mu_sleep: Some(55.0),
            delta_hr_onset: Some(-5.5),
            mu_ln_rmssd_sleep: Some(3.8),
            tau_p_sleep_offset: 0.0,
            dwell_adjust_sec: 0,
            wake_mad_s: Some(2.0),
        },
        wearable_floor: WearableFloor::default(),
    });
    eng_anom.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    // Anomalous Session (elevated waking HR 76 bpm > 62 + 2.5 * 2 = 67), drops to 68 bpm asleep!
    let mut out_anom = push_calm_wake(&mut eng_anom, 1, 600, 76.0, true);
    assert!(eng_anom.is_session_anomalous());
    let (slp_anom, _) = push_sleep_until_state(
        &mut eng_anom,
        601,
        1600,
        76.0,
        67.0,
        true,
        DetectorState::Confirmed,
    );
    out_anom.extend(slp_anom);
    assert!(
        confirmed_ts(&out_anom).is_some(),
        "Anomalous Session must still detect relative sleep onset"
    );
}

#[test]
fn slice4_tiered_gaps_and_post_sleep_1_to_1_session_splitting() {
    // Tier 1 (<= 2 min): pauses Candidate dwell in place without resetting
    let mut eng1 = default_engine();
    eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng1, 1, 600, 68.0, true);
    let (_, cand_sec) = push_sleep_until_state(
        &mut eng1,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Candidate,
    );
    assert_eq!(eng1.state(), DetectorState::Candidate);

    // Inject a 90 s SignalLost gap -> ShortPause keeps Candidate in place
    let _ = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (cand_sec + 1) * 1000,
        status: StreamStatus::SignalLost,
    }));
    let resume1_sec = cand_sec + 91;
    let gap1_out = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: resume1_sec * 1000,
        status: StreamStatus::Streaming,
    }));
    assert!(gap1_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::ShortPause,
            ..
        }
    )));
    assert_eq!(eng1.current_session_index(), Some(1));
    assert_eq!(eng1.state(), DetectorState::Candidate);

    // Tier 2 (2-15 min): resets Candidate to Monitoring and enforces 2 min stabilization
    let _ = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (resume1_sec + 1) * 1000,
        status: StreamStatus::SignalLost,
    }));
    let resume2_sec = resume1_sec + 361; // 6 min
    let gap2_out = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: resume2_sec * 1000,
        status: StreamStatus::Streaming,
    }));
    assert!(gap2_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::MediumStabilize,
            ..
        }
    )));
    assert_eq!(eng1.current_session_index(), Some(1));
    assert_eq!(eng1.state(), DetectorState::Monitoring);

    // During 2 min (8 clean epochs = 120 s) stabilization after Tier 2 gap, must not re-enter Candidate
    let stab_out = push_sleep(
        &mut eng1,
        resume2_sec + 1,
        resume2_sec + 110,
        60.0,
        60.0,
        true,
    );
    assert!(!stab_out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            to: DetectorState::Candidate,
            ..
        }
    )));

    // Tier 3 (> 15 min): closes Monitoring Session and opens session 2 on resume
    let _ = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (resume2_sec + 111) * 1000,
        status: StreamStatus::SignalLost,
    }));
    let resume3_sec = resume2_sec + 111 + 960; // 16 min
    let gap3_out = eng1.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: resume3_sec * 1000,
        status: StreamStatus::Streaming,
    }));
    assert!(gap3_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::LongSessionClose,
            ..
        }
    )));
    assert!(gap3_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s) if s.session_index == 1 && s.end_reason == SessionEndReason::GapExceeded
    )));
    assert_eq!(eng1.current_session_index(), Some(2));
    assert_eq!(eng1.state(), DetectorState::Warmup);

    // Sustained gap timeout (>= 15 min) without stream resume closes session to Idle
    let mut eng_idle = default_engine();
    assert_eq!(eng_idle.state(), DetectorState::Idle);
    assert_eq!(eng_idle.gap_deadline_ms(), None);
    assert!(eng_idle.check_gap_timeout(100_000).is_empty());
    assert_eq!(eng_idle.state(), DetectorState::Idle);

    // Session opened via Streaming and then disconnected without receiving packets
    let mut eng_silent = default_engine();
    eng_silent.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 10_000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng_silent.state(), DetectorState::Warmup);
    assert_eq!(eng_silent.gap_deadline_ms(), None);
    eng_silent.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 20_000,
        status: StreamStatus::Disconnected,
    }));
    assert_eq!(eng_silent.gap_deadline_ms(), Some(20_000 + 900_000 + 1));
    assert!(eng_silent.check_gap_timeout(20_000 + 900_000).is_empty());
    assert_eq!(eng_silent.state(), DetectorState::Warmup);
    let silent_timeout = eng_silent.check_gap_timeout(20_000 + 900_001);
    assert!(silent_timeout.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.end_reason == SessionEndReason::GapExceeded && s.end_ts_ms == 20_000
    )));
    assert_eq!(eng_silent.state(), DetectorState::Idle);

    let mut eng_timeout = default_engine();
    eng_timeout.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_timeout, 1, 600, 68.0, true);
    assert_eq!(eng_timeout.state(), DetectorState::Monitoring);
    assert_eq!(eng_timeout.current_session_index(), Some(1));

    // Disconnect at t = 600s (600_000 ms)
    let _ = eng_timeout.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_000,
        status: StreamStatus::Disconnected,
    }));
    assert_eq!(eng_timeout.gap_started_ms(), Some(600_000));
    assert_eq!(eng_timeout.gap_deadline_ms(), Some(1_500_001));

    // Check timeout after 10 minutes (1_200_000 ms = 600s after gap) -> gap NOT exceeded yet
    let no_timeout_out = eng_timeout.check_gap_timeout(1_200_000);
    assert!(no_timeout_out.is_empty());
    assert_eq!(eng_timeout.state(), DetectorState::Monitoring);
    assert_eq!(eng_timeout.current_session_index(), Some(1));

    // Check timeout at 15m 0s (1_500_000 ms) -> not exceeded yet (<= 900_000 ms)
    let at_limit_out = eng_timeout.check_gap_timeout(1_500_000);
    assert!(at_limit_out.is_empty());
    assert_eq!(eng_timeout.state(), DetectorState::Monitoring);

    // Check timeout after 15 minutes and 1 ms (1_500_001 ms > 900s) -> closes session to Idle
    let timeout_out = eng_timeout.check_gap_timeout(1_500_001);
    assert!(timeout_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::LongSessionClose,
            ..
        }
    )));
    assert!(timeout_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1
                && s.end_reason == SessionEndReason::GapExceeded
                && s.end_ts_ms == 600_000
    )));
    assert_eq!(eng_timeout.state(), DetectorState::Idle);
    assert_eq!(eng_timeout.current_session_index(), Some(1));
    assert_eq!(eng_timeout.gap_started_ms(), None);
    assert_eq!(eng_timeout.gap_deadline_ms(), None);

    // Post-sleep SustainedWakefulness closes session directly into Standby without opening session 2
    let mut eng_split = default_engine();
    eng_split.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_split, 1, 600, 68.0, true);
    let (out_s1, tc_sec) = push_sleep_until_state(
        &mut eng_split,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Confirmed,
    );
    let tc = confirmed_ts(&out_s1).expect("Confirmed");
    eng_split.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: tc + 30_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng_split.state(), DetectorState::Sleeping);
    assert_eq!(eng_split.current_session_index(), Some(1));

    // User wakes up and stays awake >= 20 min at elevated waking HR (78 bpm)
    let split_out = push_calm_wake(&mut eng_split, tc_sec + 35, tc_sec + 1500, 78.0, true);
    assert!(split_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s) if s.session_index == 1 && s.end_reason == SessionEndReason::SustainedWakefulness
    )));
    assert_eq!(eng_split.state(), DetectorState::Standby);
    assert_eq!(eng_split.current_session_index(), Some(1));
    assert!(
        !split_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. }))
    );

    // Path B: DesktopActivity + HR rebound closes session directly into Standby without opening session 2
    let mut eng_desk = default_engine();
    eng_desk.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_desk, 1, 600, 68.0, true);
    let (out_d, td_sec) = push_sleep_until_state(
        &mut eng_desk,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Confirmed,
    );
    let tcd = confirmed_ts(&out_d).expect("Confirmed");
    eng_desk.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: tcd + 30_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng_desk.state(), DetectorState::Sleeping);
    let mut rebound_out = push_calm_wake(&mut eng_desk, td_sec + 35, td_sec + 190, 72.0, true);
    rebound_out.extend(
        eng_desk.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
            ts_ms: (td_sec + 191) * 1000,
            kind: DesktopActivityKind::UserInput,
        })),
    );
    assert!(rebound_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s) if s.session_index == 1 && s.end_reason == SessionEndReason::DesktopWakeRebound
    )));
    assert_eq!(eng_desk.state(), DetectorState::Standby);
    assert_eq!(eng_desk.current_session_index(), Some(1));
    assert!(
        !rebound_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. }))
    );

    // Post-filter feed_epoch_features matches Epoch stream seamlessly
    let mut eng_direct = default_engine();
    eng_direct.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut direct_eps = Vec::new();
    for o in push_calm_wake(&mut eng_direct, 1, 520, 68.0, true) {
        if let EngineOutput::EpochEmitted(ep) = o {
            direct_eps.push(ep);
        }
    }
    let mut eng_fe = default_engine();
    let mut replayed_eps = Vec::new();
    for ep in &direct_eps {
        for o in eng_fe.feed_epoch_features(
            ep.ts_ms,
            ep.features.clone(),
            ep.hrv_valid,
            ep.coverage,
            ep.flatline_stale,
        ) {
            if let EngineOutput::EpochEmitted(r) = o {
                replayed_eps.push(r);
            }
        }
    }
    assert_eq!(eng_fe.state(), eng_direct.state());
    assert_eq!(replayed_eps.len(), direct_eps.len());
}

fn run_trace_collecting_confirmed(
    events: &[EngineEvent],
    priors: CalibrationPriors,
) -> (Vec<i64>, Vec<Epoch>, Vec<EngineOutput>) {
    let mut engine = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors,
        wearable_floor: WearableFloor::default(),
    });
    let mut confirmed = Vec::new();
    let mut epochs = Vec::new();
    let mut all_out = Vec::new();

    for ev in events {
        let outputs = engine.handle_event(ev.clone());
        let mut trigger_expire_at = None;
        for o in &outputs {
            match o {
                EngineOutput::EpochEmitted(ep) => epochs.push(ep.clone()),
                EngineOutput::StateChanged {
                    ts_ms,
                    to: DetectorState::Confirmed,
                    ..
                } => {
                    confirmed.push(*ts_ms);
                    trigger_expire_at = Some(*ts_ms);
                }
                _ => {}
            }
        }
        all_out.extend(outputs);
        if let Some(ts) = trigger_expire_at {
            // Simulate immediate grace expiry for multi-onset 1:1 split tests
            all_out.extend(engine.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
                ts_ms: ts,
                outcome: GraceResult::Expired,
            })));
        }
    }
    (confirmed, epochs, all_out)
}

#[test]
fn tier1_sleep_positives_paired_parity_and_slow_gradual_descent() {
    use common::synthetic::{Phenotype, StageKind, generate_paired_trace, inject_rr_corruption};

    let scenarios = [
        (
            101_u64,
            Phenotype::typical(),
            CalibrationPriors::cold_start(),
            "cold_typical",
        ),
        (
            202_u64,
            Phenotype::athletic_low_rhr(),
            CalibrationPriors {
                maturity: CalibrationMaturity::Learning,
                mu_wake: Some(50.0),
                wake_median: None,
                sigma_wake: Some(2.1),
                mu_sleep: Some(44.0),
                delta_hr_onset: Some(-6.0),
                mu_ln_rmssd_sleep: Some(4.2),
                tau_p_sleep_offset: 0.0,
                dwell_adjust_sec: 0,
                wake_mad_s: Some(2.2),
            },
            "learning_athletic",
        ),
        (
            303_u64,
            Phenotype::high_rhr(),
            CalibrationPriors {
                maturity: CalibrationMaturity::Calibrated,
                mu_wake: Some(80.0),
                wake_median: None,
                sigma_wake: Some(2.3),
                mu_sleep: Some(71.0),
                delta_hr_onset: Some(-8.5),
                mu_ln_rmssd_sleep: Some(3.3),
                tau_p_sleep_offset: 0.0,
                dwell_adjust_sec: 0,
                wake_mad_s: Some(2.4),
            },
            "calibrated_high_rhr",
        ),
    ];

    for (seed, pheno, priors, label) in scenarios {
        let trace = generate_paired_trace(
            seed,
            pheno,
            &[
                StageKind::QuietWake { duration_sec: 1200 }, // 20 min calm wake
                StageKind::N1Onset { duration_sec: 480 },    // 8 min N1 descent
                StageKind::N2Sleep { duration_sec: 1500 },   // 25 min consolidated N2
            ],
        );
        let onset_ms = trace.onset_sec.unwrap() * 1000;

        let (conf_rr, eps_rr, _) = run_trace_collecting_confirmed(&trace.bpm_rr, priors.clone());
        let (conf_bpm, eps_bpm, _) = run_trace_collecting_confirmed(&trace.bpm_only_gt5, priors);

        assert_eq!(
            conf_rr.len(),
            1,
            "{label} BPM+RR expected 1 onset, got {:?}",
            conf_rr
        );
        assert_eq!(
            conf_bpm.len(),
            1,
            "{label} BPM-only expected 1 onset, got {:?}",
            conf_bpm
        );

        let lat_rr_min = (conf_rr[0] - onset_ms) as f64 / 60_000.0;
        let lat_bpm_min = (conf_bpm[0] - onset_ms) as f64 / 60_000.0;
        assert!(
            (3.0..=15.0).contains(&lat_rr_min),
            "{label} BPM+RR latency {lat_rr_min:.2} min outside [+3, +15] min (P_end={:.3})",
            eps_rr.last().unwrap().p_sleep
        );
        assert!(
            (5.0..=18.0).contains(&lat_bpm_min),
            "{label} BPM-only latency {lat_bpm_min:.2} min outside [+5, +18] min (P_end={:.3})",
            eps_bpm.last().unwrap().p_sleep
        );

        let paired_diff_min = lat_bpm_min - lat_rr_min;
        assert!(
            (0.0..=4.0).contains(&paired_diff_min),
            "{label} paired latency gap {paired_diff_min:.2} min outside +2 +/- 2 min (rr={lat_rr_min:.2}, bpm={lat_bpm_min:.2}, cand_rr_p={:.3}, cand_bpm_p={:.3})",
            eps_rr
                .iter()
                .find(|e| e.ts_ms >= conf_rr[0] - 180_000)
                .map(|e| e.p_sleep)
                .unwrap_or(0.0),
            eps_bpm
                .iter()
                .find(|e| e.ts_ms >= conf_bpm[0] - 300_000)
                .map(|e| e.p_sleep)
                .unwrap_or(0.0),
        );
    }

    // Slow gradual descent (18 min ramp -> N2) verifying baseline freezes at P(SleepNREM) >= 0.30
    let slow_trace = generate_paired_trace(
        404,
        Phenotype::typical(),
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 1080 }, // very slow 18 min descent
            StageKind::N2Sleep { duration_sec: 1200 },
        ],
    );
    let slow_onset_ms = slow_trace.onset_sec.unwrap() * 1000;
    let (conf_slow, eps_slow, _) =
        run_trace_collecting_confirmed(&slow_trace.bpm_rr, CalibrationPriors::cold_start());
    assert_eq!(conf_slow.len(), 1, "slow gradual descent must still detect");
    let freeze_ep = eps_slow
        .iter()
        .find(|e| e.ts_ms > slow_onset_ms && e.p_sleep >= 0.30)
        .expect("must freeze baseline at P >= 0.30");
    assert!(freeze_ep.baseline_frozen);

    // Mid-session > 5% RR corruption -> |ΔP| <= 0.15 marginalization parity and still detects
    // Inject once the slow 18-minute N1 ramp has entered sleep transition (+240 s) so we measure
    // HRV marginalization parity rather than the mid-sigmoid logistic inflection.
    let corrupted_rr = inject_rr_corruption(
        &slow_trace.bpm_rr,
        slow_onset_ms + 240_000,
        slow_onset_ms + 900_000,
        5, // 20% RR artifacts
    );
    let (conf_corr, eps_corr, _) =
        run_trace_collecting_confirmed(&corrupted_rr, CalibrationPriors::cold_start());
    assert_eq!(
        conf_corr.len(),
        1,
        "corrupted RR must fall back seamlessly to BPM-only"
    );
    for w in eps_corr.windows(2) {
        if w[0].hrv_valid && !w[1].hrv_valid {
            let dp = (w[1].p_sleep - w[0].p_sleep).abs();
            assert!(
                dp <= 0.15,
                "mid-session HRV dropout |ΔP| = {dp:.3} exceeded 0.15"
            );
        }
    }

    // Mid-night wake without disconnect enters Standby and prevents phantom second session;
    // reconnecting after disconnect re-arms and detects a second onset in session 2.
    let split_trace = generate_paired_trace(
        505,
        Phenotype::typical(),
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 360 },
            StageKind::N2Sleep { duration_sec: 900 },
            StageKind::PostSleepWake {
                duration_sec: 1440,
                elevation_bpm: 12.0,
            }, // 24 min elevated wake -> closes session 1 into Standby
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 360 },
            StageKind::N2Sleep { duration_sec: 900 },
        ],
    );
    let (conf_split, _, out_split) =
        run_trace_collecting_confirmed(&split_trace.bpm_rr, CalibrationPriors::cold_start());
    assert_eq!(
        conf_split.len(),
        1,
        "continuous stream after post-sleep Standby must not auto-open a second session"
    );
    assert!(out_split.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1 && s.end_reason == SessionEndReason::SustainedWakefulness
    )));
    assert!(!out_split.iter().any(|o| matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 2,
            ..
        }
    )));

    // Re-arming by disconnecting and reconnecting after post-sleep Standby detects the second onset.
    let mut eng_rearm = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor::default(),
    });
    let mut conf_rearm = Vec::new();
    let mut rearmed = false;
    for ev in &split_trace.bpm_rr {
        let outs = eng_rearm.handle_event(ev.clone());
        let mut expire_ts = None;
        let mut wake_close_ts = None;
        for o in &outs {
            match o {
                EngineOutput::StateChanged {
                    ts_ms,
                    to: DetectorState::Confirmed,
                    ..
                } => {
                    conf_rearm.push(*ts_ms);
                    expire_ts = Some(*ts_ms);
                }
                EngineOutput::SessionEnded(s)
                    if s.end_reason == SessionEndReason::SustainedWakefulness =>
                {
                    wake_close_ts = Some(s.end_ts_ms);
                }
                _ => {}
            }
        }
        if let Some(ts_ms) = expire_ts {
            let _ = eng_rearm.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
                ts_ms,
                outcome: GraceResult::Expired,
            }));
        }
        if let Some(end_ts) = wake_close_ts
            && !rearmed
        {
            rearmed = true;
            assert_eq!(eng_rearm.state(), DetectorState::Standby);
            let _ = eng_rearm.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
                ts_ms: end_ts + 500,
                reason: StreamDisconnectReason::Remote,
            }));
            assert_eq!(eng_rearm.state(), DetectorState::Idle);
            let _ = eng_rearm.handle_event(EngineEvent::StreamState(StreamState {
                ts_ms: end_ts + 900,
                status: StreamStatus::Streaming,
            }));
            assert_eq!(eng_rearm.state(), DetectorState::Warmup);
        }
    }
    assert_eq!(
        conf_rearm.len(),
        2,
        "disconnect + reconnect after post-sleep Standby must re-arm and detect session 2 onset"
    );
}

#[test]
fn tier1_hard_wake_negatives_zero_false_positives() {
    use common::synthetic::{Phenotype, StageKind, generate_paired_trace};

    let wake_scenarios = [
        (
            "motionless_movie_110min",
            vec![
                StageKind::QuietWake { duration_sec: 6600 }, // 110 min motionless movie
            ],
        ),
        (
            "post_workout_22bpm_recovery_then_wake",
            vec![
                StageKind::PostWorkoutCooldown {
                    duration_sec: 900,
                    initial_excess_bpm: 22.0,
                },
                StageKind::QuietWake { duration_sec: 3600 }, // 60 min normal wake afterward
            ],
        ),
        (
            "brief_drowsy_dips_arousing_before_dwell",
            vec![
                StageKind::QuietWake { duration_sec: 900 },
                StageKind::DrowsyDip {
                    duration_sec: 150,
                    dip_bpm: 4.5,
                },
                StageKind::QuietWake { duration_sec: 900 },
                StageKind::DrowsyDip {
                    duration_sec: 180,
                    dip_bpm: 5.0,
                },
                StageKind::QuietWake { duration_sec: 1800 },
            ],
        ),
        (
            "active_desk_spikes_excluded_from_baseline",
            vec![
                StageKind::QuietWake { duration_sec: 900 },
                StageKind::ActiveWakeSpike {
                    duration_sec: 180,
                    elevation_bpm: 18.0, // > +15%
                },
                StageKind::QuietWake { duration_sec: 1800 },
                StageKind::ActiveWakeSpike {
                    duration_sec: 120,
                    elevation_bpm: 22.0,
                },
                StageKind::QuietWake { duration_sec: 1800 },
            ],
        ),
    ];

    for seed in [11_u64, 29_u64, 47_u64] {
        for (name, stages) in &wake_scenarios {
            let trace = generate_paired_trace(seed, Phenotype::typical(), stages);
            for (mode, events) in [("BPM+RR", &trace.bpm_rr), ("BPM-only", &trace.bpm_only_gt5)] {
                let (conf, eps, _) =
                    run_trace_collecting_confirmed(events, CalibrationPriors::cold_start());
                assert!(
                    conf.is_empty(),
                    "wake-negative FP in {name} ({mode}, seed {seed}): confirmed at {:?} (max P={:.3}, warmup_end={:?}, at_conf={:?})",
                    conf,
                    eps.iter().map(|e| e.p_sleep).fold(0.0_f64, f64::max),
                    eps.iter()
                        .find(|e| e.state == DetectorState::Monitoring)
                        .map(|e| (
                            e.ts_ms,
                            e.baseline_mu_hr,
                            e.baseline_sigma_hr,
                            e.features.hr_bpm_60s,
                            e.p_sleep
                        )),
                    eps.iter()
                        .find(|e| e.ts_ms >= conf[0] - 300_000 && e.p_sleep >= 0.30)
                        .map(|e| (
                            e.ts_ms,
                            e.baseline_mu_hr,
                            e.baseline_sigma_hr,
                            e.features.hr_bpm_60s,
                            e.features.z_hr,
                            e.features.r_var_120s,
                            e.features.hr_slope_4m,
                            e.p_sleep
                        ))
                );
            }
        }
    }
}

#[test]
fn tier1_gt5_optical_lock_ramp_flatlines_hampel_and_silent_gaps() {
    use common::synthetic::{
        Phenotype, StageKind, generate_paired_trace, inject_flatline, inject_gt5_optical_lock_ramp,
        inject_hampel_spikes, inject_silent_gap,
    };

    let base = generate_paired_trace(
        777,
        Phenotype::typical(),
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep { duration_sec: 1500 },
        ],
    );

    // 1) GT5 ~9.3 s optical lock ramp + Hampel motion spikes
    let gt5_ramp = inject_gt5_optical_lock_ramp(&base.bpm_only_gt5, 9_300);
    let gt5_spiked = inject_hampel_spikes(&gt5_ramp, &[120, 450, 1000, 1150], 60.0);
    let (conf_gt5, _, _) =
        run_trace_collecting_confirmed(&gt5_spiked, CalibrationPriors::cold_start());
    assert_eq!(
        conf_gt5.len(),
        1,
        "GT5 ramp + Hampel spikes must detect sleep cleanly"
    );

    // 2) 60 s N2 plateau (NO false flatline) vs 130 s frozen BPM-only flatline vs 35 s frozen BPM+RR flatline
    let plateau_60s = inject_flatline(&base.bpm_only_gt5, 1_600_000, 1_660_000, false);
    let (_, eps_plat, _) =
        run_trace_collecting_confirmed(&plateau_60s, CalibrationPriors::cold_start());
    assert!(
        eps_plat
            .iter()
            .filter(|e| e.ts_ms >= 1_600_000 && e.ts_ms <= 1_660_000)
            .all(|e| !e.flatline_stale),
        "60 s BPM-only plateau must not flag flatline_stale"
    );

    let frozen_130s = inject_flatline(&base.bpm_only_gt5, 1_600_000, 1_735_000, false);
    let (_, eps_f130, _) =
        run_trace_collecting_confirmed(&frozen_130s, CalibrationPriors::cold_start());
    assert!(
        eps_f130
            .iter()
            .any(|e| e.ts_ms >= 1_720_000 && e.flatline_stale),
        "130 s BPM-only flatline must flag flatline_stale"
    );

    let frozen_rr_35s = inject_flatline(&base.bpm_rr, 1_600_000, 1_640_000, true);
    let (_, eps_frr, _) =
        run_trace_collecting_confirmed(&frozen_rr_35s, CalibrationPriors::cold_start());
    assert!(
        eps_frr
            .iter()
            .any(|e| e.ts_ms >= 1_630_000 && e.flatline_stale),
        "35 s BPM+RR flatline must flag flatline_stale"
    );

    // 3) Silent 3-tier gaps without explicit StreamState (emulating GT5 silent off-wrist halt)
    let g1 = inject_silent_gap(&base.bpm_only_gt5, 700_000, 760_000, false); // 60 s <= 2 min
    let (_, _, out_g1) = run_trace_collecting_confirmed(&g1, CalibrationPriors::cold_start());
    assert!(out_g1.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::ShortPause,
            ..
        }
    )));

    let g2 = inject_silent_gap(&base.bpm_only_gt5, 700_000, 1_000_000, false); // 5 min in 2-15 min
    let (_, _, out_g2) = run_trace_collecting_confirmed(&g2, CalibrationPriors::cold_start());
    assert!(out_g2.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::MediumStabilize,
            ..
        }
    )));

    let g3 = inject_silent_gap(&base.bpm_only_gt5, 700_000, 1_700_000, false); // 16.6 min > 15 min
    let (_, _, out_g3) = run_trace_collecting_confirmed(&g3, CalibrationPriors::cold_start());
    assert!(out_g3.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::LongSessionClose,
            ..
        }
    )));
    assert!(out_g3.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s) if s.end_reason == SessionEndReason::GapExceeded
    )));
}

#[test]
fn review_regression_desktop_candidate_cancel_grace_outcomes_single_gap_and_rr_drop_flatline() {
    // 1) DesktopActivity cancels Candidate and unfreezes baseline in Monitoring;
    //    GraceResult::AbortedNoPenalty returns to Monitoring with 0 FP and no cooldown;
    //    GraceResult::PostTriggerRapidWake returns Sleeping -> Monitoring with 15 min cooldown + FP.
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 68.0, true);
    let (_, cand_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1400,
        68.0,
        60.0,
        true,
        DetectorState::Candidate,
    );
    assert_eq!(eng.state(), DetectorState::Candidate);

    let desk_out = eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: (cand_sec + 1) * 1000,
        kind: DesktopActivityKind::UserInput,
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(desk_out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Candidate,
            to: DetectorState::Monitoring,
            ..
        }
    )));

    // Push back to Confirmed, then test AbortedNoPenalty -> 0 FP, no cooldown
    let (_, conf_sec) = push_sleep_until_state(
        &mut eng,
        cand_sec + 2,
        cand_sec + 800,
        60.0,
        59.0,
        true,
        DetectorState::Confirmed,
    );
    let abort_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (conf_sec + 5) * 1000,
        outcome: GraceResult::AbortedNoPenalty,
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        !abort_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { .. }))
    );

    // Confirm again -> Expired -> Sleeping -> PostTriggerRapidWake -> Monitoring + FP + cooldown
    let (_, conf2_sec) = push_sleep_until_state(
        &mut eng,
        conf_sec + 6,
        conf_sec + 800,
        59.0,
        58.0,
        true,
        DetectorState::Confirmed,
    );
    eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (conf2_sec + 30) * 1000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);
    let rapid_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (conf2_sec + 60) * 1000,
        outcome: GraceResult::PostTriggerRapidWake,
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        rapid_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { counted: true, .. }))
    );

    // 2) Single GapResolved emission: StreamState(SignalLost) + StreamState(Streaming) + next HrPacket
    //    must emit GapResolved exactly ONCE (no double-counting on next HrPacket).
    let mut eng_gap = default_engine();
    eng_gap.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_gap, 1, 60, 68.0, false);
    eng_gap.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 61_000,
        status: StreamStatus::SignalLost,
    }));
    let g_stream = eng_gap.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 140_000,
        status: StreamStatus::Streaming,
    }));
    let g_pkt = eng_gap.handle_event(EngineEvent::HrPacket(HrPacket {
        ts_ms: 141_000,
        bpm: 68.0,
        rr_ms: vec![],
        contact_status: ContactStatus::Contact,
    }));
    let resolved_count = g_stream
        .iter()
        .chain(g_pkt.iter())
        .filter(|o| matches!(o, EngineOutput::GapResolved { .. }))
        .count();
    assert_eq!(resolved_count, 1, "expected exactly 1 GapResolved event");

    // 3) BPM+RR -> BPM-only transition: dropping rr_ms must reset 30 s BPM+RR flatline state
    //    and enforce the 120 s BPM-only threshold (no false flatline at 35 s).
    let mut eng_switch = default_engine();
    eng_switch.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    for sec in 1..=25_i64 {
        eng_switch.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 60.0,
            rr_ms: vec![1000.0],
            contact_status: ContactStatus::Contact,
        }));
    }
    let mut switch_eps = Vec::new();
    for sec in 26..=75_i64 {
        for o in eng_switch.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 60.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                switch_eps.push(ep);
            }
        }
    }
    assert!(
        switch_eps.iter().all(|ep| !ep.flatline_stale),
        "steady BPM for 50 s after dropping RR must not trigger 30 s BPM+RR flatline"
    );
}

#[test]
fn tier1_calibrated_and_cold_start_post_workout_recovery_zero_false_positives() {
    use common::synthetic::{Phenotype, StageKind, generate_paired_trace};

    let calibrated_priors = CalibrationPriors {
        maturity: CalibrationMaturity::Calibrated,
        mu_wake: Some(68.0),
        wake_median: None,
        sigma_wake: Some(2.2),
        mu_sleep: Some(60.0),
        delta_hr_onset: Some(-8.0),
        mu_ln_rmssd_sleep: Some(3.75),
        tau_p_sleep_offset: 0.0,
        dwell_adjust_sec: 0,
        wake_mad_s: Some(2.3),
    };

    for (label, priors) in [
        ("cold_start", CalibrationPriors::cold_start()),
        ("calibrated", calibrated_priors),
    ] {
        for (seed, dur) in [(17_u64, 900_i64), (83_u64, 1080_i64)] {
            let trace = generate_paired_trace(
                seed,
                Phenotype::typical(),
                &[
                    StageKind::PostWorkoutCooldown {
                        duration_sec: dur,
                        initial_excess_bpm: 22.0,
                    },
                    StageKind::QuietWake { duration_sec: 3600 },
                ],
            );
            for (mode, events) in [("BPM+RR", &trace.bpm_rr), ("BPM-only", &trace.bpm_only_gt5)] {
                let (conf, _, _) = run_trace_collecting_confirmed(events, priors.clone());
                assert!(
                    conf.is_empty(),
                    "post-workout recovery FP in {label} ({mode}, seed {seed}, dur {dur}s): {:?}",
                    conf
                );
            }
        }
    }
}

fn push_rsa_sleep(
    engine: &mut SleepEngine,
    start_sec: i64,
    end_sec: i64,
    target_bpm: f64,
    rsa_amp_ms: f64,
) -> Vec<EngineOutput> {
    let mut out = Vec::new();
    for sec in start_sec..=end_sec {
        let bpm = target_bpm + 0.3 * (sec as f64 * 0.4).sin();
        let phase = (sec as f64) * std::f64::consts::TAU / 6.0;
        let rr_ms = vec![60_000.0 / bpm + rsa_amp_ms * phase.sin()];
        out.extend(engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms,
            contact_status: ContactStatus::Contact,
        })));
    }
    out
}

fn enter_sleeping_engine() -> (SleepEngine, i64) {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 68.0, true);
    let (_, t_conf_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1800,
        68.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(eng.state(), DetectorState::Confirmed);
    let g_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (t_conf_sec + 1) * 1000,
        outcome: GraceResult::Expired,
    }));
    assert!(g_out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            to: DetectorState::Sleeping,
            ..
        }
    )));
    (eng, t_conf_sec + 2)
}

fn extract_session_ended(outputs: &[EngineOutput]) -> &bpmute::sleep_engine::SessionSummary {
    outputs
        .iter()
        .find_map(|o| match o {
            EngineOutput::SessionEnded(s) => Some(s),
            _ => None,
        })
        .expect("Monitoring Session must emit SessionEnded")
}

fn push_wake_arousal(
    engine: &mut SleepEngine,
    start_sec: i64,
    max_end_sec: i64,
    base_bpm: f64,
) -> (Vec<EngineOutput>, i64) {
    let mut out = Vec::new();
    for sec in start_sec..=max_end_sec {
        let bpm = base_bpm + 8.0 * (sec as f64 * 0.35).sin();
        let phase = (sec as f64) * std::f64::consts::TAU / 6.0;
        let rr_ms = vec![60_000.0 / bpm + 4.0 * phase.sin()];
        let step_out = engine.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms,
            contact_status: ContactStatus::Contact,
        }));
        let ended = step_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionEnded(_)));
        out.extend(step_out);
        if ended {
            return (out, sec);
        }
    }
    (out, max_end_sec)
}

#[test]
fn wake_tail_excluded_on_sustained_wakefulness_session_close() {
    use common::synthetic::{Phenotype, StageKind, generate_paired_trace};

    // Real physiological BPM+RR trace: 15 min QuietWake -> 7 min N1 -> 12 min N2 (~60 bpm) -> 24 min PostSleepWake (~84 bpm).
    let pheno = Phenotype::typical();
    let trace = generate_paired_trace(
        42,
        pheno,
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep { duration_sec: 720 },
            StageKind::PostSleepWake {
                duration_sec: 1440,
                elevation_bpm: 18.0,
            },
        ],
    );

    let mut eng = default_engine();
    let mut summary = None;
    let mut grace_delivered = false;
    for ev in &trace.bpm_rr {
        let out = eng.handle_event(ev.clone());
        for o in &out {
            if let EngineOutput::StateChanged {
                ts_ms,
                to: DetectorState::Confirmed,
                ..
            } = o
                && !grace_delivered
            {
                grace_delivered = true;
                let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
                    ts_ms: ts_ms + 1_000,
                    outcome: GraceResult::Expired,
                }));
            }
            if let EngineOutput::SessionEnded(s) = o {
                summary = Some(s.clone());
            }
        }
        if summary.is_some() {
            break;
        }
    }

    let summary = summary.expect("PostSleepWake must close the Monitoring Session");
    assert_eq!(summary.end_reason, SessionEndReason::SustainedWakefulness);
    let sleep_mu = summary.sleep_mu_hr.expect("sleep_mu_hr must be present");
    let target_sleep_hr = pheno.quiet_wake_hr - pheno.sleep_drop_bpm;
    assert!(
        (target_sleep_hr - 2.0..=target_sleep_hr + 2.5).contains(&sleep_mu),
        "trailing PostSleepWake tail must be excluded from sleep_mu_hr (expected ~{target_sleep_hr:.1}, got {sleep_mu:.2})",
    );
    let var_ratio = summary
        .observed_hr_var_ratio
        .expect("observed_hr_var_ratio must be present");
    assert!(
        var_ratio < 0.65,
        "trailing wake tail must not inflate observed_hr_var_ratio (got {var_ratio:.3})"
    );
    let ln_rmssd = summary
        .sleep_ln_rmssd
        .expect("sleep_ln_rmssd must be present");
    assert!(
        ln_rmssd > 3.2,
        "trailing wake tail must not depress sleep_ln_rmssd (got {ln_rmssd:.3})"
    );
}

#[test]
fn wake_tail_rejoined_on_sleep_resume_and_excluded_on_gap_close() {
    let (mut eng, t0) = enter_sleeping_engine();

    // 3 min sleep (56 bpm) -> 4 min light/excursion (67 bpm, p_sleep < 0.30) -> 3 min sleep (56 bpm)
    // -> 5 min wake tail (88 bpm) -> >15 min disconnection (GapExceeded).
    let t1 = t0 + 180;
    let _ = push_rsa_sleep(&mut eng, t0, t1, 56.0, 25.0);
    let t2 = t1 + 240;
    let exc_out = push_rsa_sleep(&mut eng, t1 + 1, t2, 67.0, 20.0);
    assert!(
        exc_out.iter().any(|o| matches!(
            o,
            EngineOutput::EpochEmitted(ep) if ep.p_sleep < 0.30
        )),
        "mid-sleep 67 bpm excursion must drop below 0.30"
    );
    let t3 = t2 + 180;
    let _ = push_rsa_sleep(&mut eng, t2 + 1, t3, 56.0, 25.0);
    let t4 = t3 + 300;
    let _ = push_rsa_sleep(&mut eng, t3 + 1, t4, 88.0, 4.0);

    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (t4 + 1) * 1000,
        status: StreamStatus::Disconnected,
    }));
    let gap_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (t4 + 960) * 1000,
        status: StreamStatus::Streaming,
    }));
    let gap_summary = extract_session_ended(&gap_out);
    assert_eq!(gap_summary.end_reason, SessionEndReason::GapExceeded);
    let gap_mu = gap_summary.sleep_mu_hr.unwrap();
    assert!(
        (56.5..=67.5).contains(&gap_mu),
        "rejoined mid-sleep excursion must lift median above 56.5 while final 88 bpm wake tail is dropped (got {gap_mu:.2})"
    );
}

#[test]
fn wake_tail_excluded_on_rebound_and_promoted_when_committed_empty() {
    let (mut eng, s_start) = enter_sleeping_engine();
    let s_end = s_start + 300;
    let _ = push_rsa_sleep(&mut eng, s_start, s_end, 56.0, 25.0);
    eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: (s_end + 1) * 1000,
        kind: DesktopActivityKind::UserInput,
    }));
    let (reb_out, _) = push_wake_arousal(&mut eng, s_end + 2, s_end + 400, 88.0);
    let reb_summary = extract_session_ended(&reb_out);
    assert_eq!(reb_summary.end_reason, SessionEndReason::DesktopWakeRebound);
    let reb_mu = reb_summary.sleep_mu_hr.unwrap();
    assert!(
        (54.5..=57.5).contains(&reb_mu),
        "DesktopWakeRebound must exclude trailing wake tail from sleep_mu_hr (got {reb_mu:.2})"
    );
    assert!(
        reb_summary.observed_hr_var_ratio.unwrap() < 0.65,
        "DesktopWakeRebound must exclude trailing wake tail from observed_hr_var_ratio"
    );

    // Fallback: if Sleeping closes with only p_sleep < 0.30 wake_tail epochs (empty committed buffer),
    // finalize_medians promotes wake_tail rather than returning None.
    use bpmute::sleep_engine::EpochFeatures;
    let mut eng_fb = default_engine();
    eng_fb.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut ts = 15_000_i64;
    let wake_feat = EpochFeatures {
        hr_bpm_60s: 68.0,
        z_hr: 0.0,
        hr_slope_4m: 0.0,
        r_var_120s: 0.95,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    for _ in 0..32 {
        eng_fb.feed_epoch_features(ts, wake_feat.clone(), false, 1.0, false);
        ts += 15_000;
    }
    let sleep_feat = EpochFeatures {
        hr_bpm_60s: 54.0,
        z_hr: -2.6,
        hr_slope_4m: -0.3,
        r_var_120s: 0.35,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    while eng_fb.state() != DetectorState::Confirmed {
        eng_fb.feed_epoch_features(ts, sleep_feat.clone(), false, 1.0, false);
        ts += 15_000;
    }
    eng_fb.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: ts,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng_fb.state(), DetectorState::Sleeping);

    let high_wake_feat = EpochFeatures {
        hr_bpm_60s: 88.0,
        z_hr: 5.0,
        hr_slope_4m: 0.8,
        r_var_120s: 1.8,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    let mut fb_summary = None;
    for _ in 0..90 {
        ts += 15_000;
        for o in eng_fb.feed_epoch_features(ts, high_wake_feat.clone(), false, 1.0, false) {
            if let EngineOutput::SessionEnded(s) = o {
                fb_summary = Some(s);
            }
        }
        if fb_summary.is_some() {
            break;
        }
    }
    let fb_summary = fb_summary.expect("SustainedWakefulness must close fallback session");
    assert!(
        fb_summary.sleep_mu_hr.is_some_and(|hr| hr > 80.0),
        "empty committed buffer must promote wake_tail fallback on close"
    );
}

#[test]
fn bpm_only_low_rvar_above_baseline_does_not_spike_to_sleep() {
    use bpmute::sleep_engine::EpochFeatures;

    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    let mut ts = 15_000_i64;
    let wake_feat = EpochFeatures {
        hr_bpm_60s: 64.0,
        z_hr: 0.0,
        hr_slope_4m: 0.0,
        r_var_120s: 0.90,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    for _ in 0..32 {
        eng.feed_epoch_features(ts, wake_feat.clone(), false, 1.0, false);
        ts += 15_000;
    }
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Exact Watch GT5 failure point: elevated HR above Quiet-Wake Baseline (z_hr = +1.35)
    // paired with low firmware-smoothed variability (r_var_120s = 0.38, BPM-only).
    let low_rvar_above_baseline = EpochFeatures {
        hr_bpm_60s: 66.7,
        z_hr: 1.35,
        hr_slope_4m: 0.04,
        r_var_120s: 0.38,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    for _ in 0..10 {
        let out = eng.feed_epoch_features(ts, low_rvar_above_baseline.clone(), false, 1.0, false);
        ts += 15_000;
        let ep = out
            .iter()
            .find_map(|o| match o {
                EngineOutput::EpochEmitted(e) => Some(e),
                _ => None,
            })
            .expect("epoch emitted");
        assert!(
            ep.p_sleep < 0.50,
            "low r_var with z_hr=+1.35 must not spike p_sleep >= 0.50 (got {:.3})",
            ep.p_sleep
        );
        assert_eq!(eng.state(), DetectorState::Monitoring);
    }
}

#[test]
fn rem_cycle_quiet_wake_plateau_does_not_split_sleeping_session() {
    use common::synthetic::{Phenotype, StageKind, generate_paired_trace};

    let pheno = Phenotype::typical(); // quiet_wake_hr = 66.0, sleep_drop_bpm = 7.5
    let trace = generate_paired_trace(
        777,
        pheno,
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep { duration_sec: 900 },
            // 25-min REM / light-sleep plateau slightly above quiet_wake_hr (z_hr < 2.0)
            StageKind::PostSleepWake {
                duration_sec: 1500,
                elevation_bpm: 2.0,
            },
            StageKind::N2Sleep { duration_sec: 900 },
            // 24-min real morning active wake-up
            StageKind::PostSleepWake {
                duration_sec: 1440,
                elevation_bpm: 16.0,
            },
        ],
    );

    let mut eng = default_engine();
    let mut confirmed_count = 0_usize;
    let mut rem_quiet_wake_epochs = 0_usize;
    let mut closed_summaries = Vec::new();
    let mut grace_delivered = false;

    let rem_start_ms = (900 + 420 + 900) * 1000_i64;
    let rem_end_ms = rem_start_ms + 1500 * 1000_i64;

    for ev in &trace.bpm_only_gt5 {
        for o in eng.handle_event(ev.clone()) {
            match o {
                EngineOutput::StateChanged {
                    ts_ms,
                    to: DetectorState::Confirmed,
                    ..
                } => {
                    confirmed_count += 1;
                    if !grace_delivered {
                        grace_delivered = true;
                        let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
                            ts_ms: ts_ms + 1_000,
                            outcome: GraceResult::Expired,
                        }));
                    }
                }
                EngineOutput::EpochEmitted(ep)
                    if (rem_start_ms..rem_end_ms).contains(&ep.ts_ms)
                        && ep.p_sleep < 0.30
                        && ep.p_active_wake < 0.50 =>
                {
                    rem_quiet_wake_epochs += 1;
                }
                EngineOutput::SessionEnded(s) => {
                    assert!(
                        s.end_ts_ms >= rem_end_ms,
                        "REM QuietWake plateau must not split Sleeping session early (ended at {} ms)",
                        s.end_ts_ms
                    );
                    closed_summaries.push(s);
                }
                _ => {}
            }
        }
    }

    assert!(
        rem_quiet_wake_epochs >= 40,
        "expected >= 10 min of QuietWake epochs during REM plateau, got {rem_quiet_wake_epochs}"
    );
    assert_eq!(
        confirmed_count, 1,
        "overnight REM plateau must produce exactly 1 Confirmed onset"
    );
    assert_eq!(closed_summaries.len(), 1);
    let summary = &closed_summaries[0];
    assert_eq!(summary.end_reason, SessionEndReason::SustainedWakefulness);
    let sleep_mu = summary.sleep_mu_hr.expect("sleep_mu_hr must be recorded");
    let target_sleep_hr = pheno.quiet_wake_hr - pheno.sleep_drop_bpm;
    assert!(
        sleep_mu <= target_sleep_hr + 4.0,
        "morning wake tail must be excluded from sleep_mu_hr (got {sleep_mu:.2})"
    );
}

#[test]
fn tiered_disconnect_close_window_boundaries_and_tightening() {
    // 1. Explicit Remote disconnect closes at 2 min + 1 ms (120_001 ms), NOT 120_000 ms,
    // with end_ts_ms = gap_started_ms and SessionEndReason::GapExceeded.
    let mut eng_remote = default_engine();
    eng_remote.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_remote, 1, 600, 68.0, true);
    assert_eq!(eng_remote.state(), DetectorState::Monitoring);

    let dc_ts = 600_000;
    eng_remote.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: dc_ts,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng_remote.gap_started_ms(), Some(dc_ts));
    assert_eq!(eng_remote.gap_deadline_ms(), Some(dc_ts + 120_001));
    assert!(eng_remote.check_gap_timeout(dc_ts + 120_000).is_empty());
    assert_eq!(eng_remote.state(), DetectorState::Monitoring);

    let closed_out = eng_remote.check_gap_timeout(dc_ts + 120_001);
    assert!(closed_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::LongSessionClose,
            ..
        }
    )));
    assert!(closed_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1
                && s.end_reason == SessionEndReason::GapExceeded
                && s.end_ts_ms == dc_ts
    )));
    assert_eq!(eng_remote.state(), DetectorState::Idle);
    assert_eq!(eng_remote.gap_started_ms(), None);
    assert_eq!(eng_remote.gap_deadline_ms(), None);

    // 2. Resuming within 2 min (<= 120_000 ms) after Remote disconnect continues same session without resetting Warmup.
    let mut eng_resume = default_engine();
    eng_resume.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_resume, 1, 600, 68.0, true);
    assert_eq!(eng_resume.state(), DetectorState::Monitoring);

    eng_resume.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_000,
        reason: StreamDisconnectReason::Remote,
    }));
    let resume_out = eng_resume.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_000 + 120_000,
        status: StreamStatus::Streaming,
    }));
    assert!(resume_out.iter().any(|o| matches!(
        o,
        EngineOutput::GapResolved {
            tier: GapTier::ShortPause,
            ..
        }
    )));
    assert_eq!(eng_resume.current_session_index(), Some(1));
    assert_eq!(eng_resume.state(), DetectorState::Monitoring);
    assert_eq!(eng_resume.gap_started_ms(), None);
    assert_eq!(eng_resume.gap_deadline_ms(), None);

    // Resuming at 120_001 ms after Remote disconnect closes session 1 (GapExceeded) and opens session 2 (Warmup).
    eng_resume.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 800_000,
        reason: StreamDisconnectReason::Remote,
    }));
    let late_resume_out = eng_resume.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 800_000 + 120_001,
        status: StreamStatus::Streaming,
    }));
    assert!(late_resume_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1
                && s.end_reason == SessionEndReason::GapExceeded
                && s.end_ts_ms == 800_000
    )));
    assert_eq!(eng_resume.current_session_index(), Some(2));
    assert_eq!(eng_resume.state(), DetectorState::Warmup);

    // 3. Explicit Timeout disconnect keeps 15 min tolerance (900_000 ms open, 900_001 ms closes).
    let mut eng_timeout = default_engine();
    eng_timeout.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_timeout, 1, 600, 68.0, true);
    eng_timeout.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_000,
        reason: StreamDisconnectReason::Timeout,
    }));
    assert_eq!(eng_timeout.gap_started_ms(), Some(600_000));
    assert_eq!(eng_timeout.gap_deadline_ms(), Some(600_000 + 900_001));
    assert!(eng_timeout.check_gap_timeout(600_000 + 900_000).is_empty());
    let timeout_out = eng_timeout.check_gap_timeout(600_000 + 900_001);
    assert!(timeout_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.end_reason == SessionEndReason::GapExceeded && s.end_ts_ms == 600_000
    )));
    assert_eq!(eng_timeout.state(), DetectorState::Idle);

    // 4. SignalLost followed by Remote tightens deadline while preserving original gap_started_ms.
    let mut eng_tighten = default_engine();
    eng_tighten.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_tighten, 1, 600, 68.0, true);
    eng_tighten.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_000,
        status: StreamStatus::SignalLost,
    }));
    assert_eq!(eng_tighten.gap_started_ms(), Some(600_000));
    assert_eq!(eng_tighten.gap_deadline_ms(), Some(600_000 + 900_001));

    eng_tighten.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 660_000,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng_tighten.gap_started_ms(), Some(600_000));
    assert_eq!(eng_tighten.gap_deadline_ms(), Some(660_000 + 120_001));
    assert!(eng_tighten.check_gap_timeout(660_000 + 120_000).is_empty());
    let tighten_out = eng_tighten.check_gap_timeout(660_000 + 120_001);
    assert!(tighten_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.end_reason == SessionEndReason::GapExceeded && s.end_ts_ms == 600_000
    )));

    // 5. Late Remote disconnect must never extend an already-closer SignalLost deadline.
    let mut eng_no_extend = default_engine();
    eng_no_extend.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_no_extend, 1, 600, 68.0, true);
    eng_no_extend.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_000,
        status: StreamStatus::SignalLost,
    }));
    eng_no_extend.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_000 + 850_000,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng_no_extend.gap_started_ms(), Some(600_000));
    assert_eq!(eng_no_extend.gap_deadline_ms(), Some(600_000 + 900_001));

    // 6. Remote disconnect followed by StreamState(Disconnected) must never extend the 2-min deadline.
    let mut eng_order = default_engine();
    eng_order.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_order, 1, 600, 68.0, true);
    eng_order.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_000,
        reason: StreamDisconnectReason::Remote,
    }));
    eng_order.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_050,
        status: StreamStatus::Disconnected,
    }));
    assert_eq!(eng_order.gap_started_ms(), Some(600_000));
    assert_eq!(eng_order.gap_deadline_ms(), Some(600_000 + 120_001));

    // 7. Timeout disconnect upgraded to Remote preserves gap_started_ms and tightens deadline.
    let mut eng_upgrade = default_engine();
    eng_upgrade.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_upgrade, 1, 600, 68.0, true);
    eng_upgrade.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_000,
        reason: StreamDisconnectReason::Timeout,
    }));
    assert_eq!(eng_upgrade.gap_started_ms(), Some(600_000));
    assert_eq!(eng_upgrade.gap_deadline_ms(), Some(600_000 + 900_001));
    eng_upgrade.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 600_050,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng_upgrade.gap_started_ms(), Some(600_000));
    assert_eq!(eng_upgrade.gap_deadline_ms(), Some(600_050 + 120_001));
    let upgrade_out = eng_upgrade.check_gap_timeout(600_050 + 120_001);
    assert!(upgrade_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.end_reason == SessionEndReason::GapExceeded && s.end_ts_ms == 600_000
    )));
}

#[test]
fn manual_close_session_during_active_gap_and_precondition_rejections() {
    use bpmute::sleep_engine::ManualCloseError;

    // 1. Idle engine rejects manual close with NoActiveSession
    let mut eng = default_engine();
    assert_eq!(eng.state(), DetectorState::Idle);
    let idle_err = eng.manual_close_session().unwrap_err();
    assert_eq!(idle_err, ManualCloseError::NoActiveSession);
    assert_eq!(eng.state(), DetectorState::Idle);

    // 2. Active streaming engine rejects manual close with StreamingActive
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 68.0, true);
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert_eq!(eng.gap_started_ms(), None);

    let stream_err = eng.manual_close_session().unwrap_err();
    assert_eq!(stream_err, ManualCloseError::StreamingActive);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // 3. Disconnect gap allows immediate manual close anchored to gap_started_ms
    let dc_ts = 600_000;
    eng.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: dc_ts,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng.gap_started_ms(), Some(dc_ts));
    assert_eq!(eng.gap_deadline_ms(), Some(dc_ts + 120_001));

    let close_outputs = eng.manual_close_session().unwrap();
    assert_eq!(eng.state(), DetectorState::Idle);
    assert_eq!(eng.gap_started_ms(), None);
    assert_eq!(eng.gap_deadline_ms(), None);

    assert!(close_outputs.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            to: DetectorState::Idle,
            ..
        }
    )));
    assert!(close_outputs.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1
                && s.end_reason == SessionEndReason::ManualClose
                && s.end_ts_ms == dc_ts
    )));

    // 4. Subsequent manual close rejected as Idle
    let subsequent_err = eng.manual_close_session().unwrap_err();
    assert_eq!(subsequent_err, ManualCloseError::NoActiveSession);
}

#[test]
fn pre_candidate_baseline_snapshot_propagated_to_summary() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 72.0, true);
    let (_, cand_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1400,
        72.0,
        60.0,
        true,
        DetectorState::Candidate,
    );
    assert_eq!(eng.state(), DetectorState::Candidate);

    let out = eng.force_close_session((cand_sec + 10) * 1000, SessionEndReason::StreamEnded);
    let summary = extract_session_ended(&out);
    assert!(summary.pre_candidate_mu_hr.is_some());
    assert!(summary.pre_candidate_sigma_hr.is_some());
    assert!(summary.pre_candidate_ln_rmssd.is_some());
    let pre_mu = summary.pre_candidate_mu_hr.unwrap();
    assert!((pre_mu - 72.0).abs() < 2.0);
}

#[test]
fn pre_candidate_baseline_is_none_when_session_closes_in_monitoring() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 400, 70.0, true);
    let out = eng.force_close_session(401_000, SessionEndReason::StreamEnded);
    let summary = extract_session_ended(&out);
    assert_eq!(summary.pre_candidate_mu_hr, None);
    assert_eq!(summary.pre_candidate_sigma_hr, None);
    assert_eq!(summary.pre_candidate_ln_rmssd, None);
}

#[test]
fn pre_candidate_cleared_when_candidate_reset_to_monitoring() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 72.0, true);
    let (_, cand_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1400,
        72.0,
        60.0,
        true,
        DetectorState::Candidate,
    );
    assert_eq!(eng.state(), DetectorState::Candidate);

    let out = eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: (cand_sec + 2) * 1000,
        kind: DesktopActivityKind::UserInput,
    }));
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Candidate,
            to: DetectorState::Monitoring,
            ..
        }
    )));
    assert_eq!(eng.state(), DetectorState::Monitoring);

    let close_out = eng.force_close_session((cand_sec + 10) * 1000, SessionEndReason::StreamEnded);
    let summary = extract_session_ended(&close_out);
    assert_eq!(summary.candidate_ts_ms, None);
    assert_eq!(summary.pre_candidate_mu_hr, None);
    assert_eq!(summary.pre_candidate_sigma_hr, None);
    assert_eq!(summary.pre_candidate_ln_rmssd, None);
}

#[test]
fn standby_entered_directly_when_streaming_outside_active_hours() {
    let mut eng = default_engine();
    assert_eq!(eng.state(), DetectorState::Idle);
    assert_eq!(eng.current_session_index(), None);

    eng.set_active_hours(false);

    let out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 1000,
        status: StreamStatus::Streaming,
    }));

    assert_eq!(eng.state(), DetectorState::Standby);
    assert_eq!(eng.current_session_index(), None);
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Idle,
            to: DetectorState::Standby,
            ..
        }
    )));
    assert!(
        !out.iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. }))
    );
}

#[test]
fn standby_entered_directly_on_hr_packet_outside_active_hours() {
    let mut eng = default_engine();
    assert_eq!(eng.state(), DetectorState::Idle);
    assert_eq!(eng.current_session_index(), None);

    eng.set_active_hours(false);

    let out = eng.handle_event(EngineEvent::HrPacket(HrPacket {
        ts_ms: 1000,
        bpm: 72.0,
        rr_ms: vec![833.0],
        contact_status: ContactStatus::Contact,
    }));

    assert_eq!(eng.state(), DetectorState::Standby);
    assert_eq!(eng.current_session_index(), None);
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Idle,
            to: DetectorState::Standby,
            ..
        }
    )));
    assert!(
        !out.iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. }))
    );
}

#[test]
fn standby_bypasses_candidate_evaluation_under_sleep_hr() {
    let mut eng = default_engine();
    eng.set_active_hours(false);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);

    // Feed 30 minutes (1800s) of sleep-inducing heart rate (50 bpm, low variability)
    let out = push_sleep(&mut eng, 1, 1800, 52.0, 48.0, true);

    // Engine must remain in Standby and never transition to Candidate, Confirmed, or Sleeping
    assert_eq!(eng.state(), DetectorState::Standby);
    assert_eq!(eng.current_session_index(), None);
    assert!(out.iter().all(|o| !matches!(
        o,
        EngineOutput::StateChanged {
            to: DetectorState::Candidate | DetectorState::Confirmed | DetectorState::Sleeping,
            ..
        }
    )));
    assert!(
        !out.iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. }))
    );
}

#[test]
fn standby_disconnect_transitions_cleanly_to_idle_without_gap() {
    let mut eng = default_engine();
    eng.set_active_hours(false);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 1000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);

    // Feed some packets while in Standby
    let _ = push_sleep(&mut eng, 2, 60, 70.0, 68.0, false);
    assert_eq!(eng.state(), DetectorState::Standby);

    // Disconnect wearable
    let out = eng.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: 61_000,
        reason: StreamDisconnectReason::Remote,
    }));

    assert_eq!(eng.state(), DetectorState::Idle);
    assert_eq!(eng.gap_started_ms(), None);
    assert_eq!(eng.gap_deadline_ms(), None);
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Standby,
            to: DetectorState::Idle,
            ..
        }
    )));
    assert!(
        !out.iter()
            .any(|o| matches!(o, EngineOutput::SessionEnded(_)))
    );

    // Reconnecting enters Standby again when still outside active hours
    let re_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 65_000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(re_out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Idle,
            to: DetectorState::Standby,
            ..
        }
    )));

    // Disconnecting via StreamStatus::Disconnected also transitions cleanly to Idle
    let dis_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 70_000,
        status: StreamStatus::Disconnected,
    }));
    assert_eq!(eng.state(), DetectorState::Idle);
    assert_eq!(eng.gap_started_ms(), None);
    assert_eq!(eng.gap_deadline_ms(), None);
    assert!(dis_out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Standby,
            to: DetectorState::Idle,
            ..
        }
    )));
}

#[test]
fn session_end_reason_active_hours_expired_serde_and_display() {
    assert_eq!(
        SessionEndReason::ActiveHoursExpired.as_str(),
        "active_hours_expired"
    );
    assert_eq!(
        SessionEndReason::ActiveHoursExpired.to_string(),
        "active_hours_expired"
    );
    assert_eq!(
        "active_hours_expired".parse::<SessionEndReason>().unwrap(),
        SessionEndReason::ActiveHoursExpired
    );
    assert_eq!(
        serde_json::to_string(&SessionEndReason::ActiveHoursExpired).unwrap(),
        "\"active_hours_expired\""
    );
    assert_eq!(
        serde_json::from_str::<SessionEndReason>("\"active_hours_expired\"").unwrap(),
        SessionEndReason::ActiveHoursExpired
    );
}

#[test]
fn standby_to_warmup_session_opening_on_active_hours_entry() {
    let mut eng = default_engine();
    eng.set_active_hours(false);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 1000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);
    assert_eq!(eng.current_session_index(), None);

    // Active hours start at 22:00 (ts_ms = 100_000)
    eng.set_active_hours(true);
    let out = eng.open_session_from_standby(100_000, "active hours started");
    assert_eq!(eng.state(), DetectorState::Warmup);
    assert_eq!(eng.current_session_index(), Some(1));
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 1,
            ts_ms: 100_000,
        }
    )));
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            session_index: 1,
            ts_ms: 100_000,
            from: DetectorState::Standby,
            to: DetectorState::Warmup,
            ..
        }
    )));
}

#[test]
fn monitoring_session_closes_with_active_hours_expired_and_transitions_to_standby() {
    let mut eng = default_engine();
    eng.set_active_hours(true);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Warmup);

    // Warmup through to Monitoring with waking HR (75 bpm)
    let _ = push_sleep(&mut eng, 1, 700, 75.0, 75.0, false);
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert_eq!(eng.current_session_index(), Some(1));

    // Active hours expire at 08:00 (ts_ms = 36_000_000)
    eng.set_active_hours(false);
    let out = eng.close_active_hours_expired(36_000_000);
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(out.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            session_index: 1,
            ts_ms: 36_000_000,
            from: DetectorState::Monitoring,
            to: DetectorState::Standby,
            ..
        }
    )));
    let summary = out
        .iter()
        .find_map(|o| match o {
            EngineOutput::SessionEnded(s) => Some(s),
            _ => None,
        })
        .expect("SessionEnded must be emitted");
    assert_eq!(summary.end_reason, SessionEndReason::ActiveHoursExpired);
    assert_eq!(summary.sleeping_ts_ms, None);
    assert_eq!(summary.post_trigger_sleep_sec, 0);
}

#[test]
fn sleeping_state_preserved_across_active_hours_window_end() {
    let mut eng = default_engine();
    eng.set_active_hours(true);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_sleep(&mut eng, 1, 1500, 52.0, 48.0, true);
    let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: 1_501_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // Active hours end (08:00) -> engine marked outside active hours
    eng.set_active_hours(false);

    // Feed another hour of consolidated sleep packets outside active hours
    let _ = push_sleep(&mut eng, 101, 120, 48.0, 48.0, true);

    // State MUST remain Sleeping, session remains active and accumulating
    assert_eq!(eng.state(), DetectorState::Sleeping);
    assert_eq!(eng.current_session_index(), Some(1));
}

#[test]
fn post_sleep_wakefulness_outside_active_hours_transitions_to_standby_without_new_session() {
    let mut eng = default_engine();
    eng.set_active_hours(true);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_sleep(&mut eng, 1, 1500, 52.0, 48.0, true);
    let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: 1_501_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // 08:00 Window ends
    eng.set_active_hours(false);

    // 08:30 Desktop activity + wake rebound
    let desk_out = eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: 3_000_000,
        kind: DesktopActivityKind::UserInput,
    }));
    let _ = push_sleep(&mut eng, 201, 210, 85.0, 85.0, false);
    let rebound_out = eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: 3_150_000,
        kind: DesktopActivityKind::UserInput,
    }));

    // Must transition directly to Standby without opening a new session!
    assert_eq!(eng.state(), DetectorState::Standby);
    let combined_out: Vec<_> = desk_out.into_iter().chain(rebound_out).collect();
    let ended = combined_out.iter().find_map(|o| match o {
        EngineOutput::SessionEnded(s) => Some(s),
        _ => None,
    });
    assert!(ended.is_some());
    assert_eq!(
        ended.unwrap().end_reason,
        SessionEndReason::DesktopWakeRebound
    );
    assert!(combined_out.iter().all(|o| !matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 2,
            ..
        }
    )));
}

#[test]
fn post_sleep_wakefulness_inside_active_hours_enters_standby_and_rearms_only_on_reconnect_or_window_start()
 {
    let mut eng = default_engine();
    eng.set_active_hours(true);

    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 600, 68.0, true);
    let (out_c1, tc_sec) = push_sleep_until_state(
        &mut eng,
        601,
        1500,
        68.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    let tc1 = confirmed_ts(&out_c1).expect("Confirmed");
    let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: tc1 + 30_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // 25 min sustained wakefulness while still inside Active Hours (or 24/7 mode).
    let wake_start = tc_sec + 35;
    let wake_end = wake_start + 1500;
    let wake_out = push_calm_wake(&mut eng, wake_start, wake_end, 82.0, true);
    assert_eq!(eng.state(), DetectorState::Standby);
    assert_eq!(eng.current_session_index(), Some(1));
    assert!(wake_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 1 && s.end_reason == SessionEndReason::SustainedWakefulness
    )));
    assert!(
        !wake_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionStarted { .. })),
        "post-sleep Standby must not open a second session"
    );

    // Streaming sleep-like HR while in post-sleep Standby emits no epochs and never triggers onset.
    let standby_end = wake_end + 1800;
    let standby_out = push_sleep(&mut eng, wake_end + 1, standby_end, 52.0, 48.0, true);
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(!standby_out.iter().any(|o| matches!(
        o,
        EngineOutput::EpochEmitted(_) | EngineOutput::SessionStarted { .. }
    )));

    // Brief SignalLost during Standby must stay in Standby (not re-arm on next valid packet).
    let sig_lost_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (standby_end + 1) * 1000,
        status: StreamStatus::SignalLost,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(sig_lost_out.is_empty());
    let resume_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: (standby_end + 5) * 1000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(resume_out.is_empty());

    // Disconnecting transitions cleanly to Idle without emitting a duplicate SessionEnded.
    let dc_out = eng.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
        ts_ms: (standby_end + 10) * 1000,
        reason: StreamDisconnectReason::Remote,
    }));
    assert_eq!(eng.state(), DetectorState::Idle);
    assert!(
        !dc_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionEnded(_)))
    );

    // Reconnecting opens session #2 in Warmup.
    let s2_start = standby_end + 15;
    let reconn_out = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: s2_start * 1000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Warmup);
    assert_eq!(eng.current_session_index(), Some(2));
    assert!(reconn_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 2,
            ..
        }
    )));

    // DesktopWakeRebound inside Active Hours also transitions directly to Standby.
    let _ = push_calm_wake(&mut eng, s2_start + 1, s2_start + 600, 68.0, true);
    let (out_c2, tc2_sec) = push_sleep_until_state(
        &mut eng,
        s2_start + 601,
        s2_start + 1500,
        68.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    let tc2 = confirmed_ts(&out_c2).expect("Confirmed session 2");
    let _ = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: tc2 + 30_000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);
    eng.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: (tc2_sec + 35) * 1000,
        kind: DesktopActivityKind::UserInput,
    }));
    let reb_out = push_calm_wake(&mut eng, tc2_sec + 36, tc2_sec + 240, 86.0, true);
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(reb_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s)
            if s.session_index == 2 && s.end_reason == SessionEndReason::DesktopWakeRebound
    )));

    // Entering the next Active Hours window opens session #3 from post-sleep Standby.
    let s3_start_ms = (tc2_sec + 300) * 1000;
    let next_win_out = eng.open_session_from_standby(s3_start_ms, "active hours started");
    assert_eq!(eng.state(), DetectorState::Warmup);
    assert_eq!(eng.current_session_index(), Some(3));
    assert!(next_win_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionStarted {
            session_index: 3,
            ..
        }
    )));

    // Returning to Standby and calling force_close_session must not re-emit SessionEnded #3.
    eng.set_active_hours(false);
    let exp_out = eng.close_active_hours_expired(s3_start_ms + 5_000);
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(exp_out.iter().any(|o| matches!(
        o,
        EngineOutput::SessionEnded(s) if s.session_index == 3
    )));
    let force_out = eng.force_close_session(s3_start_ms + 10_000, SessionEndReason::StreamEnded);
    assert_eq!(eng.state(), DetectorState::Idle);
    assert!(
        !force_out
            .iter()
            .any(|o| matches!(o, EngineOutput::SessionEnded(_))),
        "force_close_session in Standby must not emit duplicate SessionEnded"
    );
}

fn run_n1_descent_with_transient_var_and_check_baseline(
    eng: &mut SleepEngine,
    all_out: &mut Vec<EngineOutput>,
    start_sec: i64,
    start_bpm: f64,
    slope_bpm_per_min: f64,
    sleep_floor_bpm: f64,
    initial_amp_bpm: f64,
) -> (i64, f64) {
    let mut sec = start_sec;
    let mut confirmed = false;
    for step in 0..900_i64 {
        let mins = step as f64 / 60.0;
        let target = (start_bpm - slope_bpm_per_min * mins).max(sleep_floor_bpm);
        let amp = if step < 120 { initial_amp_bpm } else { 0.35 };
        let bpm = target + amp * (sec as f64 * 0.45).sin();
        all_out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
        sec += 1;
        if eng.state() == DetectorState::Confirmed {
            confirmed = true;
            break;
        }
    }
    assert!(confirmed, "N1 -> N2 descent must confirm sleep onset");

    let min_descent_mu = all_out
        .iter()
        .filter_map(|o| match o {
            EngineOutput::EpochEmitted(ep) if ep.ts_ms >= start_sec * 1000 => {
                Some(ep.baseline_mu_hr)
            }
            _ => None,
        })
        .fold(f64::INFINITY, f64::min);
    assert!(
        min_descent_mu >= 66.0,
        "Quiet-Wake Baseline collapsed during N1 descent: min baseline_mu_hr = {min_descent_mu:.2} bpm"
    );

    let close_out = eng.force_close_session(sec * 1000, SessionEndReason::StreamEnded);
    let pre_mu = extract_session_ended(&close_out)
        .pre_candidate_mu_hr
        .expect("pre_candidate_mu_hr must be recorded upon confirmation");
    (sec, pre_mu)
}

#[test]
fn bpm_only_candidate_reset_and_n1_descent_preserves_quiet_wake_baseline() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    // 1. 15 min calm waking BPM-only baseline around 68 bpm.
    let mut all_out = push_calm_wake(&mut eng, 1, 900, 68.0, false);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // 2. Initial N1 descent into Candidate (BPM-only).
    let (cand_out, cand_sec) = push_sleep_until_state(
        &mut eng,
        901,
        1800,
        68.0,
        59.0,
        false,
        DetectorState::Candidate,
    );
    all_out.extend(cand_out);
    assert_eq!(eng.state(), DetectorState::Candidate);

    // 3. Brief Candidate reset with transient elevated rolling variability (arousal/posture shift).
    let mut sec = cand_sec + 1;
    let reset_deadline = sec + 180;
    while sec <= reset_deadline && eng.state() == DetectorState::Candidate {
        let bpm = 67.0 + 3.8 * (sec as f64 * 0.55).sin();
        all_out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
        sec += 1;
    }
    assert_eq!(
        eng.state(),
        DetectorState::Monitoring,
        "transient arousal variability must reset Candidate back to Monitoring"
    );

    // Continue transient variability briefly in Monitoring so p_sleep dips < 0.30 while HR stays below 68 bpm.
    for _ in 0..45 {
        let bpm = 64.5 + 3.2 * (sec as f64 * 0.55).sin();
        all_out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
        sec += 1;
    }

    // 4. Resume N1 sleep descent (negative slope with decaying residual 120s MAD) into N2 sleep until Confirmed.
    let (_, pre_mu) = run_n1_descent_with_transient_var_and_check_baseline(
        &mut eng,
        &mut all_out,
        sec,
        64.0,
        0.8,
        59.0,
        2.4,
    );

    let candidate_reset_seen = all_out.iter().any(|o| {
        matches!(
            o,
            EngineOutput::StateChanged {
                from: DetectorState::Candidate,
                to: DetectorState::Monitoring,
                ..
            }
        )
    });
    assert!(
        candidate_reset_seen,
        "expected Candidate -> Monitoring reset transition"
    );
    assert!(
        (pre_mu - 68.0).abs() < 2.0,
        "frozen Pre-Candidate Baseline must stay anchored near genuine waking HR (~68 bpm), got {pre_mu:.2}"
    );
}

#[test]
fn calibrated_post_workout_recovery_stops_purging_once_entering_quiet_wake_band() {
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors {
            maturity: CalibrationMaturity::Calibrated,
            mu_wake: Some(68.0),
            wake_median: Some(68.0),
            sigma_wake: Some(2.2),
            mu_sleep: Some(60.0),
            delta_hr_onset: Some(-8.0),
            mu_ln_rmssd_sleep: None,
            tau_p_sleep_offset: 0.0,
            dwell_adjust_sec: 0,
            wake_mad_s: Some(2.2),
        },
        wearable_floor: WearableFloor::default(),
    });
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    // 1. Steep elevated post-workout cooldown (excess 22 bpm triggers Warmup anomaly check too)
    //    settling into the calibrated quiet-wake band (<= 68 bpm).
    let mut all_out = Vec::new();
    let mut sec = 1_i64;
    for step in 0..540_i64 {
        let frac = step as f64 / 540.0;
        let target = 67.5 + 22.0 * (-3.2 * frac).exp();
        let bpm = target + 2.2 * (sec as f64 * 0.45).sin();
        all_out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
        sec += 1;
    }
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // 2. Brief 60 s calm settle (< 2 min clear streak) then N1 -> N2 descent with transient rolling
    //    variability; once inside the calibrated quiet-wake band (<= 68 bpm), purging must stop.
    for _ in 0..60 {
        let bpm = 67.5 + 2.2 * (sec as f64 * 0.45).sin();
        all_out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
        sec += 1;
    }

    let (_, pre_mu) = run_n1_descent_with_transient_var_and_check_baseline(
        &mut eng,
        &mut all_out,
        sec,
        67.5,
        0.9,
        59.5,
        2.2,
    );
    assert!(
        (66.0..=71.0).contains(&pre_mu),
        "Pre-Candidate Baseline must stay near calibrated quiet-wake band, got {pre_mu:.2}"
    );
}

#[test]
fn sustained_wakefulness_requires_20min_elevated_above_sleep_band_and_resets_on_drop() {
    use bpmute::sleep_engine::EpochFeatures;

    let make_feat = |hr: f64, z_hr: f64, slope: f64, r_var: f64| EpochFeatures {
        hr_bpm_60s: hr,
        z_hr,
        hr_slope_4m: slope,
        r_var_120s: r_var,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };

    let setup_sleeping = |wake_hr: f64, sleep_hr: f64| -> (SleepEngine, i64) {
        let mut eng = default_engine();
        eng.handle_event(EngineEvent::StreamState(StreamState {
            ts_ms: 0,
            status: StreamStatus::Streaming,
        }));
        let mut ts = 15_000_i64;
        let wake_feat = make_feat(wake_hr, 0.0, 0.0, 0.90);
        for _ in 0..32 {
            eng.feed_epoch_features(ts, wake_feat.clone(), false, 1.0, false);
            ts += 15_000;
        }
        let sleep_feat = make_feat(sleep_hr, -2.6, -0.25, 0.35);
        while eng.state() != DetectorState::Confirmed {
            eng.feed_epoch_features(ts, sleep_feat.clone(), false, 1.0, false);
            ts += 15_000;
        }
        eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
            ts_ms: ts,
            outcome: GraceResult::Expired,
        }));
        assert_eq!(eng.state(), DetectorState::Sleeping);
        // Commit sleeping HR samples into sleep_samples so committed median anchors sleep band.
        for _ in 0..8 {
            ts += 15_000;
            eng.feed_epoch_features(ts, sleep_feat.clone(), false, 1.0, false);
        }
        (eng, ts)
    };

    let assert_no_session_end =
        |eng: &mut SleepEngine, ts: &mut i64, epochs: usize, feat: &EpochFeatures, msg: &str| {
            for idx in 1..=epochs {
                *ts += 15_000;
                let out = eng.feed_epoch_features(*ts, feat.clone(), false, 1.0, false);
                assert!(
                    !out.iter()
                        .any(|o| matches!(o, EngineOutput::SessionEnded(_))),
                    "{msg} (closed at epoch {idx})"
                );
            }
        };

    // 1. z_hr = 2.5 (< 3.0) with QuietWake variability (P(ActiveWake) < 0.50) must NOT close
    //    even after 25 minutes (100 epochs).
    let (mut eng_quiet, mut ts) = setup_sleeping(68.0, 58.0);
    let mild_quiet_feat = make_feat(73.0, 2.5, 0.0, 0.70);
    for _ in 0..100 {
        ts += 15_000;
        let out = eng_quiet.feed_epoch_features(ts, mild_quiet_feat.clone(), false, 1.0, false);
        let ep = out
            .iter()
            .find_map(|o| match o {
                EngineOutput::EpochEmitted(e) => Some(e),
                _ => None,
            })
            .expect("epoch emitted");
        assert!(ep.p_active_wake < 0.50);
        assert!(
            !out.iter()
                .any(|o| matches!(o, EngineOutput::SessionEnded(_))),
            "z_hr=2.5 without P(ActiveWake)>=0.50 must not trigger SustainedWakefulness"
        );
    }

    // 2. ActiveWake with z_hr <= 0.5 (at baseline) must NOT trigger SustainedWakefulness,
    //    even after 25 minutes.
    let (mut eng_low_z, mut ts) = setup_sleeping(68.0, 58.0);
    let low_z_active_feat = make_feat(68.8, 0.4, 0.5, 1.90);
    assert_no_session_end(
        &mut eng_low_z,
        &mut ts,
        100,
        &low_z_active_feat,
        "P(ActiveWake)>=0.50 with z_hr=0.4 must not trigger SustainedWakefulness",
    );

    // 2b. Even if z_hr > 0.5 and P(ActiveWake) >= 0.50 (pathological low-baseline case),
    //     staying inside the sleeping heart-rate band (< sleep_hr + 4.0) must NOT close.
    let (mut eng_band, mut ts) = setup_sleeping(59.0, 58.0);
    let inside_sleep_band_feat = make_feat(61.5, 1.25, 0.4, 1.80);
    assert_no_session_end(
        &mut eng_band,
        &mut ts,
        100,
        &inside_sleep_band_feat,
        "HR inside sleeping band (< sleep_hr + 4.0) must not trigger SustainedWakefulness",
    );

    // 3. Elevated wakefulness for 15 min (60 epochs) followed by 1 epoch returning to baseline
    //    resets the counter immediately; then requires a full 20 continuous minutes (80 epochs)
    //    to close (not closing at 19 min 45 s = 79 epochs).
    let (mut eng_reset, mut ts) = setup_sleeping(68.0, 58.0);
    let high_wake_feat = make_feat(80.0, 3.5, 0.1, 1.60);
    assert_no_session_end(
        &mut eng_reset,
        &mut ts,
        60,
        &high_wake_feat,
        "15 min elevated wakefulness must not close yet",
    );
    // Single epoch returning toward baseline (z_hr = 0.3 <= 0.5) resets counter immediately.
    let dip_feat = make_feat(68.6, 0.3, -0.5, 0.90);
    assert_no_session_end(
        &mut eng_reset,
        &mut ts,
        1,
        &dip_feat,
        "dip back to baseline must reset counter without closing",
    );

    // Next 79 epochs (19m45s = 1185s) must NOT close yet.
    assert_no_session_end(
        &mut eng_reset,
        &mut ts,
        79,
        &high_wake_feat,
        "must not close before 20 continuous minutes",
    );
    // 80th continuous epoch (1200 s) closes cleanly with SustainedWakefulness.
    ts += 15_000;
    let close_out = eng_reset.feed_epoch_features(ts, high_wake_feat, false, 1.0, false);
    let summary = extract_session_ended(&close_out);
    assert_eq!(summary.end_reason, SessionEndReason::SustainedWakefulness);
}

#[test]
fn overnight_bpm_only_rem_rise_and_steep_sleep_reentry_stays_single_session() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    let mut all_out = Vec::new();
    let mut sec = 1_i64;
    let push_bpm_until = |eng: &mut SleepEngine,
                          out: &mut Vec<EngineOutput>,
                          start: i64,
                          count: i64,
                          stop_state: Option<DetectorState>,
                          hr_fn: &dyn Fn(i64, i64) -> f64|
     -> i64 {
        let mut s = start;
        for step in 0..count {
            let bpm = hr_fn(step, s).round();
            out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
                ts_ms: s * 1000,
                bpm,
                rr_ms: vec![],
                contact_status: ContactStatus::Contact,
            })));
            s += 1;
            if stop_state.is_some_and(|target| eng.state() == target) {
                break;
            }
        }
        s
    };

    // 1. 15 min calm waking BPM-only baseline (~68 bpm).
    sec = push_bpm_until(&mut eng, &mut all_out, sec, 900, None, &|_, s| {
        68.0 + 1.6 * (s as f64 * 0.4).sin()
    });
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // 2. Pre-onset N1 descent into Candidate, brief Candidate reset, then resumed N1 -> Confirmed.
    sec = push_bpm_until(
        &mut eng,
        &mut all_out,
        sec,
        600,
        Some(DetectorState::Candidate),
        &|step, s| {
            let target = (68.0 - 0.9 * (step as f64 / 60.0)).max(60.0);
            target + 0.35 * (s as f64 * 0.4).sin()
        },
    );
    assert_eq!(
        eng.state(),
        DetectorState::Candidate,
        "must enter Candidate during initial N1 descent"
    );

    sec = push_bpm_until(
        &mut eng,
        &mut all_out,
        sec,
        180,
        Some(DetectorState::Monitoring),
        &|_, s| 66.5 + 3.6 * (s as f64 * 0.55).sin(),
    );
    assert_eq!(eng.state(), DetectorState::Monitoring);

    sec = push_bpm_until(
        &mut eng,
        &mut all_out,
        sec,
        720,
        Some(DetectorState::Confirmed),
        &|step, s| {
            let target = (64.5 - 0.8 * (step as f64 / 60.0)).max(59.0);
            let amp = if step < 90 { 2.2 } else { 0.35 };
            target + amp * (s as f64 * 0.45).sin()
        },
    );
    assert_eq!(eng.state(), DetectorState::Confirmed);
    all_out.extend(eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: sec * 1000,
        outcome: GraceResult::Expired,
    })));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // 3. 90 min consolidated sleep (~59 bpm).
    sec = push_bpm_until(&mut eng, &mut all_out, sec, 5400, None, &|_, s| {
        59.0 + 0.6 * (s as f64 * 0.4).sin()
    });

    // 4. Mid-sleep REM/light-sleep rise (74 bpm for 14 min) followed by steep 4-min drop
    //    back to 59 bpm (~ -3.75 bpm/min slope).
    sec = push_bpm_until(&mut eng, &mut all_out, sec, 840, None, &|step, s| {
        let base = if step < 120 {
            59.0 + 15.0 * (step as f64 / 120.0)
        } else {
            74.0
        };
        base + 1.6 * (s as f64 * 0.4).sin()
    });
    let reentry_start_ms = sec * 1000;
    sec = push_bpm_until(&mut eng, &mut all_out, sec, 240, None, &|step, s| {
        (74.0 - 15.0 * (step as f64 / 240.0)) + 1.2 * (s as f64 * 0.4).sin()
    });
    let reentry_end_ms = sec * 1000;

    // 5. Another 2 hours of consolidated sleep (~59 bpm).
    sec = push_bpm_until(&mut eng, &mut all_out, sec, 7200, None, &|_, s| {
        59.0 + 0.6 * (s as f64 * 0.4).sin()
    });
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // 6. Genuine morning wake-up (~82 bpm for 25 min -> closes cleanly after 20 continuous min).
    let morning_start_ms = sec * 1000;
    let _ = push_bpm_until(&mut eng, &mut all_out, sec, 1500, None, &|step, s| {
        let base = if step < 60 {
            59.0 + 23.0 * (step as f64 / 60.0)
        } else {
            82.0
        };
        base + 1.8 * (s as f64 * 0.4).sin()
    });

    let confirmed_count = all_out
        .iter()
        .filter(|o| {
            matches!(
                o,
                EngineOutput::StateChanged {
                    to: DetectorState::Confirmed,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        confirmed_count, 1,
        "overnight session must confirm onset once"
    );

    let ended: Vec<_> = all_out
        .iter()
        .filter_map(|o| match o {
            EngineOutput::SessionEnded(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        ended.len(),
        1,
        "expected exactly 1 SessionEnded at morning wake-up"
    );
    let summary = ended[0];
    assert_eq!(summary.end_reason, SessionEndReason::SustainedWakefulness);
    assert!(
        summary.end_ts_ms >= morning_start_ms + 1_200_000,
        "must close only after >= 20 min of morning wakefulness (closed at {} ms, morning_start {} ms)",
        summary.end_ts_ms,
        morning_start_ms
    );
    let pre_mu = summary
        .pre_candidate_mu_hr
        .expect("pre_candidate_mu_hr must be recorded");
    assert!(
        (pre_mu - 68.0).abs() < 2.0,
        "Pre-Candidate Baseline must stay near 68 bpm, got {pre_mu:.2}"
    );

    let steep_reentry_epochs: Vec<_> = all_out
        .iter()
        .filter_map(|o| match o {
            EngineOutput::EpochEmitted(ep)
                if ep.ts_ms >= reentry_start_ms
                    && ep.ts_ms <= reentry_end_ms + 60_000
                    && ep.features.hr_slope_4m <= -1.5 =>
            {
                Some(ep)
            }
            _ => None,
        })
        .collect();
    assert!(
        !steep_reentry_epochs.is_empty(),
        "expected steep negative slope epochs during sleep re-entry"
    );
    for ep in steep_reentry_epochs {
        assert!(
            ep.p_active_wake < 0.50,
            "steep downward sleep re-entry (slope={:.2}) must not classify as ActiveWake (p_active={:.3})",
            ep.features.hr_slope_4m,
            ep.p_active_wake
        );
    }
}

#[test]
fn session_summary_tracks_explicit_warmup_completion_independent_of_fallback_hr() {
    // 1. Incomplete Warmup closures (after >= 1 clean epoch so fallback warmup_mu_hr is Some).
    for close_kind in [
        "stream_ended",
        "gap_exceeded",
        "manual_close",
        "active_hours",
    ] {
        let mut eng = default_engine();
        eng.set_active_hours(true);
        let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
            ts_ms: 0,
            status: StreamStatus::Streaming,
        }));
        let _ = push_calm_wake(&mut eng, 1, 90, 70.0, false);
        assert_eq!(
            eng.state(),
            DetectorState::Warmup,
            "90s must stay in Warmup for {close_kind}"
        );

        let out = match close_kind {
            "stream_ended" => eng.force_close_session(91_000, SessionEndReason::StreamEnded),
            "gap_exceeded" => {
                let _ = eng.handle_event(EngineEvent::StreamDisconnected(StreamDisconnected {
                    ts_ms: 91_000,
                    reason: StreamDisconnectReason::Remote,
                }));
                eng.check_gap_timeout(91_000 + 130_000)
            }
            "manual_close" => {
                let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
                    ts_ms: 91_000,
                    status: StreamStatus::SignalLost,
                }));
                eng.manual_close_session().expect("manual close in gap")
            }
            "active_hours" => {
                eng.set_active_hours(false);
                eng.close_active_hours_expired(91_000)
            }
            _ => unreachable!(),
        };

        let summary = extract_session_ended(&out);
        assert!(
            summary.warmup_mu_hr.is_some(),
            "fallback warmup_mu_hr is populated after 90s in {close_kind}"
        );
        assert!(
            !summary.warmup_completed,
            "warmup_completed must be false when closing during Warmup ({close_kind})"
        );
        assert!(
            summary.is_incomplete_warmup_without_onset(),
            "incomplete Warmup with no onset must flag discardable ({close_kind})"
        );
    }

    // 2. Completed Warmup -> Monitoring closures mark warmup_completed = true, and a subsequent
    //    session resets warmup_completed back to false.
    let mut eng = default_engine();
    eng.set_active_hours(true);
    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 1, 510, 70.0, false);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    let completed_out = eng.force_close_session(511_000, SessionEndReason::StreamEnded);
    let completed_summary = extract_session_ended(&completed_out);
    assert!(completed_summary.warmup_completed);
    assert!(!completed_summary.is_incomplete_warmup_without_onset());

    // Open session #2 and close before Warmup completes -> must reset to false.
    let _ = eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 600_000,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng, 601, 660, 69.0, false);
    assert_eq!(eng.state(), DetectorState::Warmup);
    let second_out = eng.force_close_session(661_000, SessionEndReason::StreamEnded);
    let second_summary = extract_session_ended(&second_out);
    assert_eq!(second_summary.session_index, 2);
    assert!(!second_summary.warmup_completed);
    assert!(second_summary.is_incomplete_warmup_without_onset());
}

#[test]
fn sleeping_snooze_and_rapid_wake_recover_to_monitoring_and_allow_later_genuine_onset() {
    fn drive_to_sleeping(eng: &mut SleepEngine) -> i64 {
        eng.handle_event(EngineEvent::StreamState(StreamState {
            ts_ms: 0,
            status: StreamStatus::Streaming,
        }));
        let _ = push_calm_wake(eng, 1, 600, 68.0, true);
        let (_, conf_sec) =
            push_sleep_until_state(eng, 601, 1400, 68.0, 56.0, true, DetectorState::Confirmed);
        let _ = push_sleep(eng, conf_sec + 1, conf_sec + 30, 56.0, 56.0, true);
        eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
            ts_ms: (conf_sec + 30) * 1000,
            outcome: GraceResult::Expired,
        }));
        assert_eq!(eng.state(), DetectorState::Sleeping);
        conf_sec
    }

    // 1) Snooze while in Sleeping: zero FP, clears sleeping accumulators, unfreezes baseline,
    //    suppresses Candidate for duration_sec, and allows a later genuine sleep onset in the same session.
    let mut eng = default_engine();
    let conf_sec = drive_to_sleeping(&mut eng);

    // Accumulate 10 minutes of false sleeping epochs at ~56 BPM so sleep_samples / post_trigger_sleep_sec are populated.
    let _ = push_calm_wake(&mut eng, conf_sec + 31, conf_sec + 630, 56.0, true);
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // Snooze for 600s (10 min) while in Sleeping.
    let snooze_ts_ms = (conf_sec + 631) * 1000;
    let snooze_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: snooze_ts_ms,
        outcome: GraceResult::Snoozed { duration_sec: 600 },
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        snooze_out.iter().any(|o| matches!(
            o,
            EngineOutput::StateChanged {
                from: DetectorState::Sleeping,
                to: DetectorState::Monitoring,
                ..
            }
        )),
        "Snooze in Sleeping must emit StateChanged(Sleeping -> Monitoring)"
    );
    assert!(
        !snooze_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { .. })),
        "Snooze in Sleeping must emit zero FalsePositiveRecorded"
    );

    // Subsequent wake epochs during snooze suppression unfreeze baseline and do not enter Candidate.
    let mid_snooze_out = push_calm_wake(&mut eng, conf_sec + 632, conf_sec + 691, 67.0, true);
    assert_eq!(eng.state(), DetectorState::Monitoring);
    let last_monitoring_ep = mid_snooze_out
        .iter()
        .rev()
        .find_map(|o| match o {
            EngineOutput::EpochEmitted(ep) => Some(ep),
            _ => None,
        })
        .expect("Monitoring epoch emitted after Snooze");
    assert!(
        !last_monitoring_ep.baseline_frozen,
        "Quiet-Wake Baseline must be unfrozen on waking Monitoring epochs after Sleeping Snooze"
    );

    // Even sleep-depth HR before snooze_ts_ms + 600_000 must stay in Monitoring.
    let _ = push_calm_wake(&mut eng, conf_sec + 692, conf_sec + 1150, 54.0, true);
    assert_eq!(
        eng.state(),
        DetectorState::Monitoring,
        "Candidate must stay suppressed until Snooze duration expires"
    );

    // Snapshots taken before a second onset must reflect cleared sleeping accumulators.
    let cleared_snap =
        eng.force_close_session((conf_sec + 1151) * 1000, SessionEndReason::StreamEnded);
    let cleared_summary = extract_session_ended(&cleared_snap);
    assert_eq!(cleared_summary.snooze_count, 1);
    assert_eq!(cleared_summary.fp_count, 0);
    assert_eq!(cleared_summary.grace_cancel_count, 0);
    assert_eq!(cleared_summary.rapid_wake_fp_count, 0);
    assert_eq!(cleared_summary.sleeping_ts_ms, None);
    assert_eq!(cleared_summary.candidate_ts_ms, None);
    assert_eq!(cleared_summary.confirmed_ts_ms, None);
    assert_eq!(cleared_summary.post_trigger_sleep_sec, 0);
    assert_eq!(cleared_summary.sleep_mu_hr, None);

    // 2) Full single-session recovery -> subsequent genuine sleep onset for BOTH Snooze and I'm Awake (PostTriggerRapidWake).
    for use_snooze in [true, false] {
        let mut eng2 = default_engine();
        let c1_sec = drive_to_sleeping(&mut eng2);
        let _ = push_sleep(&mut eng2, c1_sec + 31, c1_sec + 150, 56.0, 56.0, true);

        let recover_sec = c1_sec + 151;
        let outcome = if use_snooze {
            GraceResult::Snoozed { duration_sec: 300 }
        } else {
            GraceResult::PostTriggerRapidWake
        };
        eng2.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
            ts_ms: recover_sec * 1000,
            outcome,
        }));
        assert_eq!(eng2.state(), DetectorState::Monitoring);

        // Wait past suppression (300s for Snooze, 900s for FP cooldown) with wake HR, then fall asleep genuinely.
        let wait_end = recover_sec + if use_snooze { 360 } else { 960 };
        let _ = push_calm_wake(&mut eng2, recover_sec + 1, wait_end, 68.0, true);
        let (_, c2_sec) = push_sleep_until_state(
            &mut eng2,
            wait_end + 1,
            wait_end + 1200,
            68.0,
            53.0,
            true,
            DetectorState::Confirmed,
        );
        let _ = push_sleep(&mut eng2, c2_sec + 1, c2_sec + 30, 56.0, 53.0, true);
        let genuine_sleeping_ts = (c2_sec + 30) * 1000;
        eng2.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
            ts_ms: genuine_sleeping_ts,
            outcome: GraceResult::Expired,
        }));
        assert_eq!(eng2.state(), DetectorState::Sleeping);
        let _ = push_sleep(&mut eng2, c2_sec + 31, c2_sec + 780, 54.0, 53.0, true);

        let end_out =
            eng2.force_close_session((c2_sec + 781) * 1000, SessionEndReason::StreamEnded);
        let summary = extract_session_ended(&end_out);
        assert_eq!(
            summary.session_index, 1,
            "recovery must stay in the same Monitoring Session"
        );
        assert_eq!(summary.sleeping_ts_ms, Some(genuine_sleeping_ts));
        assert!(
            summary
                .candidate_ts_ms
                .is_some_and(|t| t > recover_sec * 1000)
        );
        assert!(
            summary
                .confirmed_ts_ms
                .is_some_and(|t| t > recover_sec * 1000)
        );
        assert!(
            summary.post_trigger_sleep_sec >= 540,
            "expected post_trigger_sleep_sec >= 540 (use_snooze={use_snooze}), got {} (state={:?})",
            summary.post_trigger_sleep_sec,
            eng2.state(),
        );
        if use_snooze {
            assert_eq!(summary.snooze_count, 1);
            assert_eq!(summary.fp_count, 0);
            assert_eq!(summary.rapid_wake_fp_count, 0);
        } else {
            assert_eq!(summary.snooze_count, 0);
            assert_eq!(summary.fp_count, 1);
            assert_eq!(summary.rapid_wake_fp_count, 1);
        }
    }
}

#[test]
fn settling_window_config_baseline_adaptation_hmm_reset_and_live_reload() {
    // 0) Default settling_window_min = 0 -> settling_until_ms is None.
    let mut eng_default = default_engine();
    eng_default.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng_default.settling_until_ms(), None);

    // 1) settling_window_min = 20 -> sets settling_until_ms from session start overlapping Warmup,
    //    and incomplete-Warmup discard semantics remain unchanged.
    let mut eng_discard = SleepEngine::new(EngineConfig {
        detection: DetectionConfig {
            settling_window_min: 20,
            ..DetectionConfig::default()
        },
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor::default(),
    });
    let t0 = 1_000_000_i64;
    eng_discard.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: t0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng_discard.state(), DetectorState::Warmup);
    assert_eq!(eng_discard.settling_until_ms(), Some(t0 + 20 * 60_000));
    // Feed only 4 minutes (< 8 min Warmup), then close -> incomplete Warmup discarded cleanly.
    let _ = push_calm_wake(
        &mut eng_discard,
        (t0 / 1000) + 1,
        (t0 / 1000) + 240,
        70.0,
        true,
    );
    let end_warmup = eng_discard.force_close_session(t0 + 241_000, SessionEndReason::StreamEnded);
    let warmup_summary = extract_session_ended(&end_warmup);
    assert!(!warmup_summary.warmup_completed);
    assert!(warmup_summary.is_incomplete_warmup_without_onset());
    assert_eq!(eng_discard.settling_until_ms(), None);

    // 2) Full 20-min Settling Window:
    //    - Warmup (0..8 min) completes at ~8 min while settling_until_ms remains Some(t0 + 20m).
    //    - During 8..20 min (ts_ms < settling_until_ms), gentle reclining descent (72 -> 61 bpm)
    //      raises P(SleepNREM) >= 0.30 (and even >= 0.85), YET Candidate is suppressed and
    //      Quiet-Wake Baseline stays unfrozen and adapts down toward ~61 bpm.
    //    - A > +15% ActiveWake spike (88 bpm) + MAD burst during settling is still rejected.
    //    - At t = 20 min (ts_ms >= settling_until_ms), settling_until_ms clears to None and
    //      HmmFilter resets to waking prior [0.15, 0.84, 0.01] so accumulated posterior
    //      does not immediately trigger Candidate.
    //    - Live config update mid-session does NOT alter current settling_until_ms, and applies
    //      to the next session.
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig {
            settling_window_min: 20,
            ..DetectionConfig::default()
        },
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor::default(),
    });
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let expected_until = 20 * 60_000_i64;
    assert_eq!(eng.settling_until_ms(), Some(expected_until));

    let mut epochs: Vec<Epoch> = Vec::new();
    let mut transitions = Vec::new();

    // Feed 0..=1500s (25 min):
    // - 1..=480s (0..8m): Warmup at 72 bpm
    // - 481..=780s (8..13m): Gentle reclining drop 72 -> 61 bpm (low variance, P(SleepNREM) >= 0.30)
    // - 781..=870s (13..14.5m): Transient ActiveWake spike > +15% (88 bpm)
    // - 871..=1199s (14.5..20m): Calm settled reclining at 61 bpm (P(SleepNREM) climbs high!)
    // - 1200..=1500s (20..25m): Settling expired; calm wake at 61 bpm -> must NOT enter Candidate
    for sec in 1..=1500_i64 {
        let (bpm, rr) = if sec <= 480 {
            let base = 72.0 + 1.8 * (sec as f64 * 0.17).sin();
            (
                base,
                vec![60_000.0 / base + 12.0 * (sec as f64 * 1.5).sin()],
            )
        } else if sec <= 780 {
            let frac = (sec - 480) as f64 / 300.0;
            let base = 72.0 - 11.0 * frac + 0.3 * (sec as f64 * 0.4).sin();
            (
                base,
                vec![60_000.0 / base + 22.0 * (sec as f64 * 1.5).sin()],
            )
        } else if sec <= 870 {
            // > +15% spike (61 * 1.15 = 70.15; 88 bpm is well above)
            let base = 88.0 + 3.0 * (sec as f64 * 0.3).sin();
            (base, vec![60_000.0 / base])
        } else if sec <= 1199 {
            let base = 61.0 + 0.3 * (sec as f64 * 0.4).sin();
            (
                base,
                vec![60_000.0 / base + 22.0 * (sec as f64 * 1.5).sin()],
            )
        } else {
            let wave = 2.6 * (sec as f64 * 0.11).sin() + 1.1 * (sec as f64 * 0.31).cos();
            let base = 61.0 + wave;
            (
                base,
                vec![60_000.0 / base + 14.0 * (sec as f64 * 1.5).sin()],
            )
        };

        for o in eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: rr,
            contact_status: ContactStatus::Contact,
        })) {
            match o {
                EngineOutput::EpochEmitted(ep) => epochs.push(ep),
                EngineOutput::StateChanged { to, ts_ms, .. } => transitions.push((to, ts_ms)),
                _ => {}
            }
        }

        // At 10 min (600s), update config live to settling_window_min = 5 -> must NOT change current session!
        if sec == 600 {
            eng.update_detection_config(DetectionConfig {
                settling_window_min: 5,
                ..DetectionConfig::default()
            });
            assert_eq!(
                eng.settling_until_ms(),
                Some(expected_until),
                "live config update must not alter currently running session settling_until_ms"
            );
        }
    }

    assert!(
        !transitions
            .iter()
            .any(|(to, _)| *to == DetectorState::Candidate),
        "Candidate must be suppressed during Settling Window and must not fire immediately upon expiration; transitions: {transitions:?}"
    );
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert_eq!(eng.settling_until_ms(), None);

    // Check epochs during 8..20 min (480_000..1_200_000):
    // - At least some epochs reached P(SleepNREM) >= 0.30 yet baseline remained unfrozen!
    let high_p_during_settling: Vec<&Epoch> = epochs
        .iter()
        .filter(|e| {
            e.state == DetectorState::Monitoring && e.ts_ms < expected_until && e.p_sleep >= 0.30
        })
        .collect();
    assert!(
        !high_p_during_settling.is_empty(),
        "reclining drop during settling should reach P(SleepNREM) >= 0.30"
    );
    assert!(
        high_p_during_settling.iter().all(|e| !e.baseline_frozen),
        "Quiet-Wake Baseline must remain unfrozen during Settling Window even when P(SleepNREM) >= 0.30"
    );

    // Baseline adapted from ~72 bpm down to ~61 bpm despite spike at 961..1050s.
    let pre_expire_ep = epochs.iter().rfind(|e| e.ts_ms < expected_until).unwrap();
    assert!(
        (pre_expire_ep.baseline_mu_hr - 61.0).abs() < 2.0,
        "Quiet-Wake Baseline should adapt to calm 61 bpm reclining wakefulness while rejecting 88 bpm spike, got {}",
        pre_expire_ep.baseline_mu_hr
    );

    // At expiry (ts_ms == expected_until = 1_200_000), HmmFilter reset to waking prior before stepping,
    // so p_sleep dropped sharply back into waking range (< 0.50).
    let expire_ep = epochs
        .iter()
        .find(|e| e.ts_ms >= expected_until)
        .expect("expiry epoch emitted");
    assert!(
        expire_ep.p_sleep < 0.50,
        "HmmFilter must reset to waking prior upon Settling Window expiration, got p_sleep={}",
        expire_ep.p_sleep
    );

    // Genuine sleep descent after settling (61 -> 52 bpm) confirms sleep normally.
    let (_, conf_sec) = push_sleep_until_state(
        &mut eng,
        1501,
        2400,
        61.0,
        52.0,
        true,
        DetectorState::Confirmed,
    );
    assert!(conf_sec > 1501);
    let _ = eng.force_close_session((conf_sec + 10) * 1000, SessionEndReason::StreamEnded);

    // 3) Next session picks up the updated settling_window_min = 5 (expires during 8-min Warmup).
    let next_start_ms = (conf_sec + 100) * 1000;
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: next_start_ms,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(
        eng.settling_until_ms(),
        Some(next_start_ms + 5 * 60_000),
        "subsequent session must use updated settling_window_min = 5"
    );
    // Advance 6 min (past 5-min settling, still inside 8-min Warmup) -> settling_until_ms clears.
    let _ = push_calm_wake(
        &mut eng,
        (next_start_ms / 1000) + 1,
        (next_start_ms / 1000) + 360,
        62.0,
        true,
    );
    assert_eq!(eng.state(), DetectorState::Warmup);
    assert_eq!(
        eng.settling_until_ms(),
        None,
        "settling_until_ms must clear once ts_ms >= settling_until_ms even during Warmup"
    );
}

#[test]
fn runtime_settling_window_controls_start_extend_skip_and_preconditions() {
    // 1. Idle rejects all settling controls.
    let mut eng = default_engine();
    assert!(matches!(
        eng.apply_settling_control(0, SettlingControlAction::Start { duration_sec: None }),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Idle,
            ..
        })
    ));
    assert!(matches!(
        eng.apply_settling_control(
            0,
            SettlingControlAction::Extend {
                duration_sec: Some(600)
            }
        ),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Idle,
            ..
        })
    ));
    assert!(matches!(
        eng.apply_settling_control(0, SettlingControlAction::Skip),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Idle,
            ..
        })
    ));

    // 2. Standby rejects all settling controls.
    eng.set_active_hours(false);
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 1_000,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Standby);
    assert!(matches!(
        eng.apply_settling_control(
            2_000,
            SettlingControlAction::Start {
                duration_sec: Some(600)
            }
        ),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Standby,
            ..
        })
    ));
    eng.force_close_session(3_000, SessionEndReason::StreamEnded);
    eng.set_active_hours(true);

    // 3. Warmup with settling_window_min == 0: Extend/Skip fail when inactive; Start uses 15m default.
    let t0 = 10_000_i64;
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: t0,
        status: StreamStatus::Streaming,
    }));
    assert_eq!(eng.state(), DetectorState::Warmup);
    assert_eq!(eng.settling_until_ms(), None);
    assert!(matches!(
        eng.apply_settling_control(
            t0 + 1_000,
            SettlingControlAction::Extend { duration_sec: None }
        ),
        Err(SettleControlError::NoActiveSettlingWindow { .. })
    ));
    assert!(matches!(
        eng.apply_settling_control(t0 + 1_000, SettlingControlAction::Skip),
        Err(SettleControlError::NoActiveSettlingWindow { .. })
    ));

    let out_start = eng
        .apply_settling_control(
            t0 + 5_000,
            SettlingControlAction::Start { duration_sec: None },
        )
        .expect("start allowed in Warmup");
    assert!(out_start.is_empty());
    assert_eq!(eng.settling_until_ms(), Some(t0 + 5_000 + 15 * 60_000));

    // Extend in Warmup clamps to max 60m remaining from current ts_ms.
    eng.apply_settling_control(
        t0 + 10_000,
        SettlingControlAction::Extend {
            duration_sec: Some(50 * 60),
        },
    )
    .expect("extend allowed in Warmup");
    assert_eq!(eng.settling_until_ms(), Some(t0 + 10_000 + 60 * 60_000));

    // Skip in Warmup clears settling_until_ms immediately.
    eng.apply_settling_control(t0 + 15_000, SettlingControlAction::Skip)
        .expect("skip allowed in Warmup when active");
    assert_eq!(eng.settling_until_ms(), None);

    // 4. Complete Warmup into Monitoring, enter Candidate, and verify Start cancels Candidate back to Monitoring.
    let _ = push_calm_wake(&mut eng, (t0 / 1000) + 16, (t0 / 1000) + 520, 72.0, true);
    let sec_after_warmup = (t0 / 1000) + 521;
    assert_eq!(eng.state(), DetectorState::Monitoring);

    let (_, cand_sec) = push_sleep_until_state(
        &mut eng,
        sec_after_warmup,
        sec_after_warmup + 600,
        72.0,
        59.0,
        true,
        DetectorState::Candidate,
    );
    assert_eq!(eng.state(), DetectorState::Candidate);

    let cancel_cand_ts = (cand_sec + 5) * 1000;
    let out_cand_settle = eng
        .apply_settling_control(
            cancel_cand_ts,
            SettlingControlAction::Start {
                duration_sec: Some(20 * 60),
            },
        )
        .expect("start allowed in Candidate and cancels back to Monitoring");
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert_eq!(eng.settling_until_ms(), Some(cancel_cand_ts + 20 * 60_000));
    assert!(out_cand_settle.iter().any(|o| matches!(
        o,
        EngineOutput::StateChanged {
            from: DetectorState::Candidate,
            to: DetectorState::Monitoring,
            ..
        }
    )));

    // During active settling in Monitoring, reclining descent keeps baseline unfrozen and Candidate suppressed.
    let mut settling_epochs = Vec::new();
    for s in (cand_sec + 6)..=(cand_sec + 180) {
        for o in eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: s * 1000,
            bpm: 60.0 + 0.3 * (s as f64 * 0.4).sin(),
            rr_ms: vec![1000.0 + 20.0 * (s as f64 * 1.5).sin()],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                settling_epochs.push(ep);
            }
        }
    }
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        settling_epochs.iter().all(|ep| !ep.baseline_frozen),
        "baseline must remain unfrozen during runtime settling"
    );

    // Skip in Monitoring clears settling_until_ms and resets HmmFilter to waking priors.
    let skip_ts = (cand_sec + 181) * 1000;
    eng.apply_settling_control(skip_ts, SettlingControlAction::Skip)
        .expect("skip allowed in Monitoring when active");
    assert_eq!(eng.settling_until_ms(), None);

    let mut post_skip_epochs = Vec::new();
    for s in (cand_sec + 182)..=(cand_sec + 215) {
        for o in eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: s * 1000,
            bpm: 60.0 + 2.0 * (s as f64 * 0.2).sin(),
            rr_ms: vec![1000.0 + 12.0 * (s as f64 * 1.5).sin()],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = o {
                post_skip_epochs.push(ep);
            }
        }
    }
    let first_post_skip = post_skip_epochs.first().expect("post-skip epoch emitted");
    assert!(
        first_post_skip.p_sleep < 0.50,
        "HmmFilter must reset to waking prior on Skip, got {}",
        first_post_skip.p_sleep
    );

    // 5. Stale/elapsed settling_until_ms (before next epoch arrives) clears lazily and rejects Extend/Skip.
    let stale_start_ts = (cand_sec + 216) * 1000;
    eng.apply_settling_control(
        stale_start_ts,
        SettlingControlAction::Start {
            duration_sec: Some(60),
        },
    )
    .expect("start 1m settling in Monitoring");
    assert_eq!(eng.settling_until_ms(), Some(stale_start_ts + 60_000));
    assert!(matches!(
        eng.apply_settling_control(stale_start_ts + 60_000, SettlingControlAction::Skip),
        Err(SettleControlError::NoActiveSettlingWindow { action: "skip" })
    ));
    assert_eq!(eng.settling_until_ms(), None);

    // 6. Confirmed and Sleeping reject all settling controls.
    let (_, conf_sec) = push_sleep_until_state(
        &mut eng,
        cand_sec + 216,
        cand_sec + 1200,
        60.0,
        51.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(eng.state(), DetectorState::Confirmed);
    assert!(matches!(
        eng.apply_settling_control(
            conf_sec * 1000,
            SettlingControlAction::Start { duration_sec: None }
        ),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Confirmed,
            ..
        })
    ));

    eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (conf_sec + 30) * 1000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);
    assert!(matches!(
        eng.apply_settling_control(
            (conf_sec + 35) * 1000,
            SettlingControlAction::Start { duration_sec: None }
        ),
        Err(SettleControlError::InvalidState {
            state: DetectorState::Sleeping,
            ..
        })
    ));
}

#[test]
fn wearable_floor_clamps_to_0_05_through_0_40_at_runtime() {
    assert_eq!(WearableFloor { hr_var_floor: 0.47 }.clamped(), 0.40);
    assert_eq!(WearableFloor { hr_var_floor: 0.80 }.clamped(), 0.40);
    assert_eq!(WearableFloor { hr_var_floor: 0.15 }.clamped(), 0.15);
    assert_eq!(WearableFloor { hr_var_floor: 0.01 }.clamped(), 0.05);
    assert_eq!(
        WearableFloor {
            hr_var_floor: f64::NAN
        }
        .clamped(),
        WearableFloor::DEFAULT_HR_VAR_FLOOR
    );

    // Even when a high hr_var_floor (0.47) is passed into SleepEngine, flat Epochs
    // must not be pushed above 0.40.
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor { hr_var_floor: 0.47 },
    });
    let mut ep_60 = None;
    for sec in 1..=75_i64 {
        for out in eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: 58.0,
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })) {
            if let EngineOutput::EpochEmitted(ep) = out
                && ep.ts_ms >= 60_000
            {
                ep_60 = Some(ep);
            }
        }
    }
    let ep_60 = ep_60.expect("60s epoch emitted");
    assert!(
        (ep_60.features.r_var_120s - 0.40).abs() < 1e-12,
        "flat epoch r_var_120s must be capped at 0.40, got {}",
        ep_60.features.r_var_120s
    );
}

fn feed_flat_features_series(
    eng: &mut SleepEngine,
    ts: &mut i64,
    count: usize,
    hr_bpm_60s: f64,
    z_hr: f64,
    hr_slope_4m: f64,
    r_var_120s: f64,
) -> Vec<Epoch> {
    use bpmute::sleep_engine::EpochFeatures;

    let feat = EpochFeatures {
        hr_bpm_60s,
        z_hr,
        hr_slope_4m,
        r_var_120s,
        ln_rmssd_60s: None,
        delta_ln_rmssd_60s: None,
        rmssd_sdnn_120s: None,
    };
    let mut emitted = Vec::with_capacity(count);
    for _ in 0..count {
        for out in eng.feed_epoch_features(*ts, feat.clone(), false, 1.0, false) {
            if let EngineOutput::EpochEmitted(ep) = out {
                emitted.push(ep);
            }
        }
        *ts += 15_000;
    }
    emitted
}

fn calibrated_priors_for_guard(
    maturity: CalibrationMaturity,
    mu_wake: f64,
    mu_sleep: f64,
    wake_mad_s: f64,
) -> CalibrationPriors {
    CalibrationPriors {
        maturity,
        mu_wake: Some(mu_wake),
        wake_median: Some(mu_wake),
        sigma_wake: Some(2.2),
        mu_sleep: Some(mu_sleep),
        delta_hr_onset: Some(mu_sleep - mu_wake),
        mu_ln_rmssd_sleep: None,
        tau_p_sleep_offset: 0.0,
        dwell_adjust_sec: 0,
        wake_mad_s: Some(wake_mad_s),
    }
}

fn replay_1hz_bpm_stream(
    eng: &mut SleepEngine,
    duration_sec: i64,
    bpm_at: impl Fn(i64) -> f64,
) -> Vec<EngineOutput> {
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let mut out = Vec::new();
    for sec in 1..=duration_sec {
        out.extend(eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm: bpm_at(sec),
            rr_ms: vec![],
            contact_status: ContactStatus::Contact,
        })));
    }
    out
}

#[test]
fn post_warmup_flat_slope_sleep_plateau_does_not_collapse_quiet_wake_baseline() {
    let mut eng = default_engine();
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng, &mut ts, 32, 68.0, 0.0, 0.0, 1.0);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Sustained sleep-level plateau (z_HR = -3.0 < -2.5) with flat/positive 4-min slope
    // and elevated r_var (1.75 <= 1.80) causing transient P(SleepNREM) < 0.30.
    let plateau = feed_flat_features_series(&mut eng, &mut ts, 48, 62.0, -3.0, 0.05, 1.75);
    assert_eq!(plateau.len(), 48);
    for ep in plateau {
        assert!(
            ep.p_sleep < 0.30,
            "test precondition: transient dip must have P(SleepNREM) < 0.30, got {}",
            ep.p_sleep
        );
        assert!(
            (ep.baseline_mu_hr - 68.0).abs() < 1e-6,
            "Quiet-Wake Baseline collapsed during flat/positive-slope sleep plateau: baseline_mu_hr={:.2}",
            ep.baseline_mu_hr
        );
    }
}

#[test]
fn calibrated_sleep_band_guard_blocks_learning_and_calibrated_but_bypasses_anomalous() {
    // 1. Learning and Calibrated non-Anomalous Sessions reject epochs in the personal mu_sleep band
    //    even when z_HR >= -2.5 (e.g., Warmup at 64 bpm, mu_sleep=60 bpm, epoch at 60.5 bpm -> z=-1.75).
    for (label, maturity, warmup_epochs) in [
        ("learning", CalibrationMaturity::Learning, 32_usize),
        ("calibrated", CalibrationMaturity::Calibrated, 20_usize),
    ] {
        let mut eng = SleepEngine::new(EngineConfig {
            detection: DetectionConfig::default(),
            priors: calibrated_priors_for_guard(maturity, 68.0, 60.0, 2.5),
            wearable_floor: WearableFloor::default(),
        });
        let mut ts = 15_000_i64;
        feed_flat_features_series(&mut eng, &mut ts, warmup_epochs, 64.0, 0.0, 0.0, 1.0);
        assert_eq!(eng.state(), DetectorState::Monitoring);
        assert!(
            !eng.is_session_anomalous(),
            "{label} session at 64 vs 68 bpm should not be anomalous"
        );

        let blocked = feed_flat_features_series(&mut eng, &mut ts, 48, 60.5, -1.75, 0.0, 1.65);
        for ep in blocked {
            assert!(
                (ep.baseline_mu_hr - 64.0).abs() < 1e-6,
                "{label} personal mu_sleep guard must block 60.5 bpm (baseline_mu_hr={:.2})",
                ep.baseline_mu_hr
            );
        }
    }

    // 2. Anomalous Session bypasses the personal mu_sleep guard and falls back to within-session
    //    z_HR < -2.5 only: Warmup at 63 vs wake_median=76 (anomalous) adapts to 60.5 (z=-1.25),
    //    but still rejects 54.0 (z=-3.25 < -2.5).
    let mut eng_anom = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Calibrated, 76.0, 60.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng_anom, &mut ts, 20, 63.0, 0.0, 0.0, 1.0);
    assert_eq!(eng_anom.state(), DetectorState::Monitoring);
    assert!(
        eng_anom.is_session_anomalous(),
        "63 vs 76 bpm must mark session anomalous"
    );

    let adapted = feed_flat_features_series(&mut eng_anom, &mut ts, 48, 60.5, -1.25, 0.0, 1.0);
    let last_mu = adapted.last().expect("adapted epoch").baseline_mu_hr;
    assert!(
        (last_mu - 60.5).abs() < 1e-6,
        "Anomalous Session must bypass mu_sleep guard and adapt within-session to 60.5 bpm, got {last_mu:.2}"
    );

    let rejected = feed_flat_features_series(&mut eng_anom, &mut ts, 48, 54.0, -3.25, 0.0, 1.65);
    for ep in rejected {
        assert!(
            (ep.baseline_mu_hr - 60.5).abs() < 1e-6,
            "Anomalous Session must still enforce z_HR < -2.5 guard against 54.0 bpm, got {:.2}",
            ep.baseline_mu_hr
        );
    }

    // 3. Sleep-band ceiling never blocks waking HR above mu_wake - 2.0 * sigma_hr:
    //    mu_wake=64.0, mu_sleep=61.0, sigma_hr=2.0 -> mu_wake - 2*sigma = 60.0 < mu_sleep + 2 = 63.0;
    //    60.5 bpm (z=-1.75) must still re-anchor normally.
    let mut eng_bound = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Calibrated, 64.0, 61.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng_bound, &mut ts, 20, 64.0, 0.0, 0.0, 1.0);
    let bounded = feed_flat_features_series(&mut eng_bound, &mut ts, 48, 60.5, -1.75, 0.0, 1.0);
    let bound_mu = bounded.last().expect("bounded epoch").baseline_mu_hr;
    assert!(
        (bound_mu - 60.5).abs() < 1e-6,
        "ceiling must never block waking HR above mu_wake - 2*sigma_hr (60.0), got {bound_mu:.2}"
    );
}

#[test]
fn cold_start_day1_seed_and_early_sessions_sleep_band_guard_behavior() {
    let assert_sleep_band_blocks =
        |priors: CalibrationPriors, test_hr: f64, z_hr: f64, ctx: &str| {
            let mut eng = SleepEngine::new(EngineConfig {
                detection: DetectionConfig::default(),
                priors,
                wearable_floor: WearableFloor::default(),
            });
            let mut ts = 15_000_i64;
            feed_flat_features_series(&mut eng, &mut ts, 32, 64.0, 0.0, 0.0, 1.0);
            assert_eq!(eng.state(), DetectorState::Monitoring);
            assert!(!eng.is_session_anomalous());

            let blocked =
                feed_flat_features_series(&mut eng, &mut ts, 48, test_hr, z_hr, 0.05, 1.65);
            assert_eq!(blocked.len(), 48);
            for ep in blocked {
                assert!(
                    ep.p_sleep < 0.30,
                    "{ctx}: test precondition requires P(SleepNREM) < 0.30, got {}",
                    ep.p_sleep
                );
                assert!(
                    (ep.baseline_mu_hr - 64.0).abs() < 1e-6,
                    "{ctx} must block {test_hr} bpm (baseline_mu_hr={:.2})",
                    ep.baseline_mu_hr
                );
            }
        };

    // 1. Cold Start with Day-1 seed (mu_sleep=Some(60.0), calibrated_wake_hr=None):
    //    Warmup at 64.0 bpm (sigma_hr=2.0) sets current_mu_hr=64.0 -> ceiling min(62.0, 64.0 - 4.0) = 60.0.
    //    Flat/positive-slope epoch at 59.5 bpm (z_HR=-2.25 >= -2.5, P(SleepNREM) < 0.30) must be blocked.
    assert_sleep_band_blocks(
        CalibrationPriors {
            maturity: CalibrationMaturity::ColdStart,
            mu_sleep: Some(60.0),
            ..CalibrationPriors::cold_start()
        },
        59.5,
        -2.25,
        "Cold Start Day-1 seed mu_sleep guard",
    );

    // 2. Cold Start with 1-2 valid sessions (mu_wake=Some(68.0), mu_sleep=Some(60.0), wake_median=None):
    //    ceiling = min(62.0, 68.0 - 4.0) = 62.0; flat epoch at 60.5 bpm (z_HR=-1.75) must be blocked.
    assert_sleep_band_blocks(
        CalibrationPriors {
            maturity: CalibrationMaturity::ColdStart,
            mu_wake: Some(68.0),
            sigma_wake: Some(2.0),
            mu_sleep: Some(60.0),
            delta_hr_onset: Some(-8.0),
            ..CalibrationPriors::cold_start()
        },
        60.5,
        -1.75,
        "Cold Start 1-2 session mu_sleep guard",
    );

    // 3. Overly high Day-1 seed ceiling safety (calibrated_wake_hr=None, mu_sleep=Some(62.0)):
    //    raw_ceiling = 64.0 would trap calm waking adaptation, but capping at current_mu_hr - 2*sigma = 60.0
    //    allows calm waking HR at 60.5 bpm (z_HR=-1.75) to re-anchor Quiet-Wake Baseline.
    let high_seed_priors = CalibrationPriors {
        maturity: CalibrationMaturity::ColdStart,
        mu_sleep: Some(62.0),
        ..CalibrationPriors::cold_start()
    };
    let mut eng_high_seed = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: high_seed_priors,
        wearable_floor: WearableFloor::default(),
    });
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng_high_seed, &mut ts, 32, 64.0, 0.0, 0.0, 1.0);
    let reanchored =
        feed_flat_features_series(&mut eng_high_seed, &mut ts, 48, 60.5, -1.75, 0.0, 1.0);
    let last_reanchored_mu = reanchored.last().expect("reanchored epoch").baseline_mu_hr;
    assert!(
        (last_reanchored_mu - 60.5).abs() < 1e-6,
        "overly high Day-1 seed must cap sleep_band_ceiling at current_mu_hr - 2*sigma_hr (60.0), got {last_reanchored_mu:.2}"
    );

    // 4. Overly high Day-1 seed via real 1 Hz EngineEvent::HrPacket stream (Warmup 72 -> calm wake 68.5,
    //    with overly high Day-1 seed mu_sleep=69.0): baseline must adapt near 68.5 without FP.
    let mut eng_stream = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors {
            maturity: CalibrationMaturity::ColdStart,
            mu_sleep: Some(69.0),
            ..CalibrationPriors::cold_start()
        },
        wearable_floor: WearableFloor::default(),
    });
    let stream_out = replay_1hz_bpm_stream(&mut eng_stream, 1600, |sec| {
        let base = if sec <= 500 {
            72.0
        } else if sec <= 740 {
            72.0 - 3.5 * (sec - 500) as f64 / 240.0
        } else {
            68.5
        };
        base + 2.8 * (sec as f64 * 0.23).sin() + 1.0 * (sec as f64 * 0.51).cos()
    });
    assert!(
        !stream_out.iter().any(|o| matches!(
            o,
            EngineOutput::StateChanged {
                to: DetectorState::Confirmed,
                ..
            }
        )),
        "calm-wake 72 -> 68.5 bpm with overly high Day-1 seed must produce zero false positives"
    );
    let final_stream_mu = stream_out
        .iter()
        .rev()
        .find_map(|o| match o {
            EngineOutput::EpochEmitted(ep) => Some(ep.baseline_mu_hr),
            _ => None,
        })
        .expect("final stream epoch");
    assert!(
        (67.0..=70.0).contains(&final_stream_mu),
        "calm-wake 72 -> 68.5 bpm with overly high Day-1 seed must re-anchor near 68.5 bpm, got {final_stream_mu:.2}"
    );

    // 5. Cold Start with mu_sleep = None preserves existing -2.5 sigma flat-reanchor protection:
    //    60.5 bpm (z=-1.75) adapts, while 55.0 bpm (z=-2.75 relative to 60.5) is rejected.
    let mut eng_unseeded = default_engine();
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng_unseeded, &mut ts, 32, 64.0, 0.0, 0.0, 1.0);
    let adapted_unseeded =
        feed_flat_features_series(&mut eng_unseeded, &mut ts, 48, 60.5, -1.75, 0.0, 1.0);
    let unseeded_mu = adapted_unseeded
        .last()
        .expect("unseeded epoch")
        .baseline_mu_hr;
    assert!(
        (unseeded_mu - 60.5).abs() < 1e-6,
        "unseeded Cold Start must adapt to 60.5 bpm (z=-1.75), got {unseeded_mu:.2}"
    );
    let blocked_unseeded =
        feed_flat_features_series(&mut eng_unseeded, &mut ts, 48, 55.0, -2.75, 0.0, 1.65);
    for ep in blocked_unseeded {
        assert!(
            (ep.baseline_mu_hr - 60.5).abs() < 1e-6,
            "unseeded Cold Start must block z=-2.75 (< -2.5) at 55.0 bpm, got {:.2}",
            ep.baseline_mu_hr
        );
    }

    // 6. Anomalous Session bypasses mu_sleep guard across all Calibration Maturity tiers.
    for (label, maturity, warmup_epochs) in [
        ("cold_start", CalibrationMaturity::ColdStart, 32_usize),
        ("learning", CalibrationMaturity::Learning, 32_usize),
        ("calibrated", CalibrationMaturity::Calibrated, 20_usize),
    ] {
        let mut eng_anom = SleepEngine::new(EngineConfig {
            detection: DetectionConfig::default(),
            priors: calibrated_priors_for_guard(maturity, 76.0, 60.0, 2.0),
            wearable_floor: WearableFloor::default(),
        });
        let mut ts = 15_000_i64;
        feed_flat_features_series(&mut eng_anom, &mut ts, warmup_epochs, 63.0, 0.0, 0.0, 1.0);
        assert_eq!(eng_anom.state(), DetectorState::Monitoring);
        assert!(
            eng_anom.is_session_anomalous(),
            "{label} session at 63 vs 76 bpm must mark session anomalous"
        );

        let adapted = feed_flat_features_series(&mut eng_anom, &mut ts, 48, 60.5, -1.25, 0.0, 1.0);
        let last_mu = adapted.last().expect("adapted epoch").baseline_mu_hr;
        assert!(
            (last_mu - 60.5).abs() < 1e-6,
            "{label} Anomalous Session must bypass mu_sleep guard and adapt to 60.5 bpm, got {last_mu:.2}"
        );

        let rejected =
            feed_flat_features_series(&mut eng_anom, &mut ts, 48, 54.0, -3.25, 0.0, 1.65);
        for ep in rejected {
            assert!(
                (ep.baseline_mu_hr - 60.5).abs() < 1e-6,
                "{label} Anomalous Session must still enforce z_HR < -2.5 guard, got {:.2}",
                ep.baseline_mu_hr
            );
        }
    }
}

#[test]
fn calm_wake_settling_post_workout_recovery_and_calibrated_settling_window_preserved() {
    let last_baseline_mu = |out: &[EngineOutput]| -> f64 {
        out.iter()
            .rev()
            .find_map(|o| match o {
                EngineOutput::EpochEmitted(ep) => Some(ep.baseline_mu_hr),
                _ => None,
            })
            .expect("final epoch emitted")
    };
    let has_confirmed = |out: &[EngineOutput]| -> bool {
        out.iter().any(|o| {
            matches!(
                o,
                EngineOutput::StateChanged {
                    to: DetectorState::Confirmed,
                    ..
                }
            )
        })
    };

    // 1. Normal calm-wake HR settling (78 -> 73 bpm, z_HR ~ -2.0 to -1.5) via HrPacket stream
    //    must re-anchor Quiet-Wake Baseline down to ~73 bpm with zero false positives.
    let mut eng_calm = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Calibrated, 76.0, 62.0, 2.4),
        wearable_floor: WearableFloor::default(),
    });
    let calm_out = replay_1hz_bpm_stream(&mut eng_calm, 1600, |sec| {
        let base = if sec <= 360 {
            78.0
        } else if sec <= 600 {
            78.0 - 5.0 * (sec - 360) as f64 / 240.0
        } else {
            73.0
        };
        base + 3.2 * (sec as f64 * 0.23).sin() + 1.2 * (sec as f64 * 0.51).cos()
    });
    assert!(
        !has_confirmed(&calm_out),
        "calm-wake 78 -> 73 bpm settling must produce zero false positives"
    );
    let final_calm_mu = last_baseline_mu(&calm_out);
    assert!(
        (71.5..=74.5).contains(&final_calm_mu),
        "calm-wake 78 -> 73 bpm must re-anchor Quiet-Wake Baseline near 73 bpm, got {final_calm_mu:.2}"
    );

    // 2. Active ColdStart post-workout recovery plateauing at quiet-wake HR well below Warmup
    //    (z_HR < -2.5 relative to Warmup) must still re-anchor during recovery clear window.
    let mut eng_recovery = default_engine();
    let rec_out = replay_1hz_bpm_stream(&mut eng_recovery, 1500, |sec| {
        let base = if sec <= 540 {
            68.0 + 26.0 * (-3.2 * (sec - 1) as f64 / 540.0).exp()
        } else {
            68.0
        };
        base + 2.4 * (sec as f64 * 0.29).sin()
    });
    assert!(
        !has_confirmed(&rec_out),
        "post-workout recovery must produce zero false positives"
    );
    let final_rec_mu = last_baseline_mu(&rec_out);
    assert!(
        (66.5..=70.0).contains(&final_rec_mu),
        "post-workout recovery must re-anchor Quiet-Wake Baseline near 68 bpm, got {final_rec_mu:.2}"
    );

    // 3. Settling Window reclining adaptation in Calibrated mode still adapts even into mu_sleep band.
    let mut eng_settle = SleepEngine::new(EngineConfig {
        detection: DetectionConfig {
            settling_window_min: 20,
            ..DetectionConfig::default()
        },
        priors: calibrated_priors_for_guard(CalibrationMaturity::Calibrated, 72.0, 61.0, 2.4),
        wearable_floor: WearableFloor::default(),
    });
    let settle_out = replay_1hz_bpm_stream(&mut eng_settle, 1300, |sec| {
        let base = if sec <= 360 {
            72.0
        } else if sec <= 660 {
            72.0 - 11.0 * (sec - 360) as f64 / 300.0
        } else {
            61.0
        };
        base + 0.5 * (sec as f64 * 0.4).sin()
    });
    let last_settle_mu = last_baseline_mu(&settle_out);
    assert!(
        (60.0..=62.5).contains(&last_settle_mu),
        "Calibrated Settling Window must adapt reclining baseline near 61 bpm, got {last_settle_mu:.2}"
    );
}

fn make_candidate_features(
    hr_bpm_60s: f64,
    z_hr: f64,
    hr_slope_4m: f64,
    r_var_120s: f64,
    hrv: Option<(f64, f64, f64)>,
) -> bpmute::sleep_engine::EpochFeatures {
    bpmute::sleep_engine::EpochFeatures {
        hr_bpm_60s,
        z_hr,
        hr_slope_4m,
        r_var_120s,
        ln_rmssd_60s: hrv.map(|(ln_r, _, _)| ln_r),
        delta_ln_rmssd_60s: hrv.map(|(_, d_ln, _)| d_ln),
        rmssd_sdnn_120s: hrv.map(|(_, _, ratio)| ratio),
    }
}

fn candidate_sleep_features() -> bpmute::sleep_engine::EpochFeatures {
    make_candidate_features(58.0, -2.6, -0.25, 0.35, None)
}

fn candidate_sub_threshold_features() -> bpmute::sleep_engine::EpochFeatures {
    make_candidate_features(67.6, -0.2, 0.20, 1.08, None)
}

fn first_emitted_epoch(out: &[EngineOutput]) -> &Epoch {
    out.iter()
        .find_map(|o| match o {
            EngineOutput::EpochEmitted(ep) => Some(ep),
            _ => None,
        })
        .expect("epoch emitted")
}

fn assert_candidate_reset_to_monitoring(out: &[EngineOutput], context: &str) {
    assert!(
        out.iter().any(|o| matches!(
            o,
            EngineOutput::StateChanged {
                from: DetectorState::Candidate,
                to: DetectorState::Monitoring,
                ..
            }
        )),
        "expected Candidate -> Monitoring transition ({context})"
    );
}

fn setup_candidate_with_epochs(target_candidate_epochs: u32) -> (SleepEngine, i64) {
    let mut eng = default_engine();
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng, &mut ts, 32, 68.0, 0.0, 0.0, 1.0);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    let mut candidate_epochs = 0_u32;
    for _ in 0..40 {
        let out = eng.feed_epoch_features(ts, candidate_sleep_features(), false, 1.0, false);
        ts += 15_000;
        if eng.state() == DetectorState::Candidate {
            candidate_epochs += 1;
            if candidate_epochs == target_candidate_epochs {
                break;
            }
        }
        assert!(
            !out.iter().any(|o| matches!(
                o,
                EngineOutput::StateChanged {
                    to: DetectorState::Confirmed,
                    ..
                }
            )),
            "must not confirm before reaching {target_candidate_epochs} Candidate epochs"
        );
    }
    assert_eq!(eng.state(), DetectorState::Candidate);
    assert_eq!(candidate_epochs, target_candidate_epochs);
    (eng, ts)
}

#[test]
fn single_sub_threshold_epoch_pauses_candidate_dwell_without_reset_and_resumes_on_recovery() {
    // Balanced BPM-only requires 300 s dwell (20 epochs at 15 s/epoch: 1 on Candidate entry + 19 steps).
    let (mut eng, mut ts) = setup_candidate_with_epochs(19);

    // Inject 1 transient sub-threshold epoch (P(SleepNREM) < 0.50, without 2-epoch arousal).
    // Must pause dwell (+0 s -> still Candidate at 285 s, NOT Confirmed and NOT reset to Monitoring).
    let dip_out =
        eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
    ts += 15_000;
    let dip_ep = first_emitted_epoch(&dip_out);
    assert!(
        dip_ep.p_sleep < 0.50,
        "precondition: transient dip must have P(SleepNREM) < 0.50, got {}",
        dip_ep.p_sleep
    );
    assert_eq!(
        eng.state(),
        DetectorState::Candidate,
        "single sub-threshold epoch at 285 s must pause dwell in Candidate rather than confirming or resetting"
    );
    assert!(
        dip_ep.baseline_frozen,
        "Quiet-Wake Baseline must remain frozen across single sub-threshold Candidate epoch"
    );

    // Next epoch recovers to P(SleepNREM) >= 0.50 -> resumes dwell from 285 s to 300 s -> Confirmed.
    let rec_out = eng.feed_epoch_features(ts, candidate_sleep_features(), false, 1.0, false);
    let rec_ep = first_emitted_epoch(&rec_out);
    assert!(
        rec_ep.p_sleep >= 0.50,
        "precondition: recovery epoch must have P(SleepNREM) >= 0.50, got {}",
        rec_ep.p_sleep
    );
    assert_eq!(
        eng.state(),
        DetectorState::Confirmed,
        "recovery after single paused epoch must complete remaining 15 s dwell to Confirmed"
    );
}

#[test]
fn two_consecutive_sub_threshold_epochs_reset_candidate_and_unfreeze_baseline() {
    let (mut eng, mut ts) = setup_candidate_with_epochs(5);

    // Epoch 1 with P(SleepNREM) < 0.50 pauses in Candidate with baseline still frozen.
    let dip1_out =
        eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
    ts += 15_000;
    let dip1_ep = first_emitted_epoch(&dip1_out);
    assert!(dip1_ep.p_sleep < 0.50);
    assert_eq!(eng.state(), DetectorState::Candidate);
    assert!(dip1_ep.baseline_frozen);

    // Epoch 2 consecutive with P(SleepNREM) < 0.50 resets Candidate -> Monitoring and unfreezes baseline.
    let dip2_out =
        eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
    ts += 15_000;
    let dip2_ep = first_emitted_epoch(&dip2_out);
    assert!(dip2_ep.p_sleep < 0.50);
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        !dip2_ep.baseline_frozen,
        "2-epoch sub-threshold Candidate reset must unfreeze Quiet-Wake Baseline"
    );
    assert_candidate_reset_to_monitoring(&dip2_out, "2-epoch sub-threshold reset");

    // Subsequent calm wake in Monitoring re-anchors the unfrozen Quiet-Wake Baseline.
    let wake_ep = feed_flat_features_series(&mut eng, &mut ts, 40, 70.0, 1.0, 0.0, 0.9);
    let last_mu = wake_ep.last().expect("wake epoch").baseline_mu_hr;
    assert!(
        last_mu > 68.1,
        "unfrozen Quiet-Wake Baseline must adapt after Candidate reset, got {last_mu:.2}"
    );
}

#[test]
fn non_consecutive_dips_preserve_candidate_and_desktop_activity_cancels_immediately() {
    // 1. Two non-consecutive single dips (separated by recovery) must reset the streak
    //    and preserve dwell progress without confirming early on paused epochs.
    let (mut eng, mut ts) = setup_candidate_with_epochs(18); // 270 s dwell (needs 2 more sleep epochs)

    // Dip #1 (+0 s -> still 270 s)
    let d1 = eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
    ts += 15_000;
    assert!(first_emitted_epoch(&d1).p_sleep < 0.50);
    assert_eq!(eng.state(), DetectorState::Candidate);

    // Recover (+15 s -> 285 s, streak cleared to 0)
    let r1 = eng.feed_epoch_features(ts, candidate_sleep_features(), false, 1.0, false);
    ts += 15_000;
    assert!(first_emitted_epoch(&r1).p_sleep >= 0.50);
    assert_eq!(eng.state(), DetectorState::Candidate);

    // Dip #2 (+0 s -> still 285 s, NOT reset because streak was cleared, and NOT Confirmed!)
    let d2 = eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
    ts += 15_000;
    assert!(first_emitted_epoch(&d2).p_sleep < 0.50);
    assert_eq!(eng.state(), DetectorState::Candidate);

    // Final recovery (+15 s -> 300 s -> Confirmed)
    let r2 = eng.feed_epoch_features(ts, candidate_sleep_features(), false, 1.0, false);
    assert!(first_emitted_epoch(&r2).p_sleep >= 0.50);
    assert_eq!(eng.state(), DetectorState::Confirmed);

    // 2. DesktopActivity during Candidate (even after a sub-threshold pause epoch) cancels
    //    immediately with zero epoch delay.
    let (mut eng_desk, mut ts_desk) = setup_candidate_with_epochs(10);
    let dip_out = eng_desk.feed_epoch_features(
        ts_desk,
        candidate_sub_threshold_features(),
        false,
        1.0,
        false,
    );
    assert!(first_emitted_epoch(&dip_out).p_sleep < 0.50);
    assert_eq!(eng_desk.state(), DetectorState::Candidate);

    let act_out = eng_desk.handle_event(EngineEvent::DesktopActivity(DesktopActivity {
        ts_ms: ts_desk + 1_000,
        kind: DesktopActivityKind::UserInput,
    }));
    assert_eq!(
        eng_desk.state(),
        DetectorState::Monitoring,
        "DesktopActivity must cancel Candidate immediately with zero epoch delay"
    );
    assert_candidate_reset_to_monitoring(&act_out, "DesktopActivity cancellation");

    ts_desk += 15_000;
    let post_act = feed_flat_features_series(&mut eng_desk, &mut ts_desk, 1, 70.0, 1.0, 0.0, 0.9);
    assert!(
        !post_act[0].baseline_frozen,
        "DesktopActivity cancellation must unfreeze Quiet-Wake Baseline immediately"
    );

    // 3. In BPM+RR mode (180 s = 12 epochs), paused hrv_valid=false sub-threshold epochs must not
    //    advance candidate_epochs or dilute hrv_frac below 0.80.
    let mut eng_rr = default_engine();
    let mut ts_rr = 15_000_i64;
    let wake_rr = make_candidate_features(68.0, 0.0, 0.0, 1.0, Some((3.4, 0.0, 0.62)));
    for _ in 0..32 {
        eng_rr.feed_epoch_features(ts_rr, wake_rr.clone(), true, 1.0, false);
        ts_rr += 15_000;
    }
    assert_eq!(eng_rr.state(), DetectorState::Monitoring);

    let sleep_rr = make_candidate_features(58.0, -2.6, -0.25, 0.35, Some((3.8, 0.25, 1.10)));
    for _ in 0..20 {
        eng_rr.feed_epoch_features(ts_rr, sleep_rr.clone(), true, 1.0, false);
        ts_rr += 15_000;
        if eng_rr.state() == DetectorState::Candidate {
            break;
        }
    }
    assert_eq!(eng_rr.state(), DetectorState::Candidate);

    // Interleave 4 non-consecutive hrv_valid=false dips across 11 valid BPM+RR epochs:
    // if paused dips counted into candidate_epochs, hrv_frac would drop to 12/16 = 0.75 < 0.80
    // (raising required dwell to 300 s). Instead, the 12th sleep epoch must confirm at 180 s.
    for _ in 0..4 {
        let dip = eng_rr.feed_epoch_features(
            ts_rr,
            candidate_sub_threshold_features(),
            false,
            1.0,
            false,
        );
        ts_rr += 15_000;
        assert!(first_emitted_epoch(&dip).p_sleep < 0.50);
        assert_eq!(eng_rr.state(), DetectorState::Candidate);

        for _ in 0..2 {
            eng_rr.feed_epoch_features(ts_rr, sleep_rr.clone(), true, 1.0, false);
            ts_rr += 15_000;
            assert_eq!(eng_rr.state(), DetectorState::Candidate);
        }
    }
    // 1 + 4*2 = 9 valid BPM+RR epochs so far; feed 2 more (11 total = 165 s), then the 12th (180 s).
    for _ in 0..2 {
        eng_rr.feed_epoch_features(ts_rr, sleep_rr.clone(), true, 1.0, false);
        ts_rr += 15_000;
        assert_eq!(eng_rr.state(), DetectorState::Candidate);
    }
    eng_rr.feed_epoch_features(ts_rr, sleep_rr, true, 1.0, false);
    assert_eq!(
        eng_rr.state(),
        DetectorState::Confirmed,
        "paused hrv_valid=false dips must not dilute BPM+RR hrv_frac or shift required dwell to 300 s"
    );
}

#[test]
fn deep_bradycardia_below_expected_z_sleep_strengthens_sleep_posterior() {
    let run_single_post_warmup_epoch = |z_hr: f64| -> f64 {
        let mut eng = default_engine();
        let mut ts = 15_000_i64;
        feed_flat_features_series(&mut eng, &mut ts, 32, 68.0, 0.0, 0.0, 1.0);
        assert_eq!(eng.state(), DetectorState::Monitoring);
        let feat = make_candidate_features(68.0 + z_hr * 2.0, z_hr, -0.10, 0.85, None);
        let out = eng.feed_epoch_features(ts, feat, false, 1.0, false);
        first_emitted_epoch(&out).p_sleep
    };

    let p_at_expected = run_single_post_warmup_epoch(-2.4);
    let p_deep = run_single_post_warmup_epoch(-5.5);
    assert!(
        p_deep > p_at_expected,
        "deeper bradycardia (z_HR=-5.5) must strengthen P(SleepNREM) relative to expected_z_sleep=-2.4 \
         (got p_deep={p_deep:.4} vs p_at_expected={p_at_expected:.4})"
    );
}

#[test]
fn sustained_sleep_drop_with_wrist_ppg_rvar_oscillations_confirms_without_collapse() {
    let mut eng = default_engine();
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng, &mut ts, 32, 72.0, 0.0, 0.0, 1.0);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Motionless flat-HR waking plateau near/above Quiet-Wake Baseline (r_var=0.40) stays zero-FP.
    for &(z_hr, hr) in &[(0.0, 72.0), (0.5, 73.0)] {
        let wake_ep = feed_flat_features_series(&mut eng, &mut ts, 24, hr, z_hr, 0.0, 0.40);
        assert_eq!(
            eng.state(),
            DetectorState::Monitoring,
            "flat-HR waking plateau at z_HR={z_hr} must stay in Monitoring"
        );
        assert!(
            wake_ep.iter().all(|ep| ep.p_sleep < 0.50),
            "flat-HR waking plateau at z_HR={z_hr} must keep P(SleepNREM) < 0.50"
        );
    }

    // Sustained -3 sigma to -5 sigma sleep drop with realistic wrist-PPG oscillations (R_var in 0.8..=1.2).
    let r_vars = [0.82, 0.96, 1.12, 1.05, 0.88, 1.18];
    let z_hrs = [-3.1, -3.5, -4.0, -4.6, -4.2, -3.4];
    let mut sleep_epochs = Vec::new();
    for step in 0..32_usize {
        let z_hr = z_hrs[step % z_hrs.len()];
        let r_var = r_vars[step % r_vars.len()];
        let feat = make_candidate_features(72.0 + z_hr * 2.0, z_hr, -0.08, r_var, None);
        let out = eng.feed_epoch_features(ts, feat, false, 1.0, false);
        ts += 15_000;
        sleep_epochs.push(first_emitted_epoch(&out).clone());
    }

    assert_eq!(
        eng.state(),
        DetectorState::Confirmed,
        "sustained -3 to -5 sigma drop with wrist-PPG R_var 0.8..1.2 must confirm sleep"
    );
    // Once settled into sleep (after initial transition epochs), P(SleepNREM) stays coherently high.
    let settled = &sleep_epochs[4..];
    assert!(
        settled.iter().all(|ep| ep.p_sleep >= 0.70),
        "P(SleepNREM) must stay coherently high (>= 0.70) without collapsing; min={:.4}",
        settled
            .iter()
            .map(|ep| ep.p_sleep)
            .fold(f64::INFINITY, f64::min)
    );
}

fn feed_cooldown_1hz_and_assert_suppressed<F>(
    eng: &mut SleepEngine,
    start_sec: i64,
    end_sec: i64,
    bpm_fn: F,
    context: &str,
) -> Vec<Epoch>
where
    F: Fn(i64) -> f64,
{
    let mut epochs = Vec::new();
    for sec in start_sec..=end_sec {
        let bpm = bpm_fn(sec);
        let out = eng.handle_event(EngineEvent::HrPacket(HrPacket {
            ts_ms: sec * 1000,
            bpm,
            rr_ms: vec![60_000.0 / bpm + 14.0 * (sec as f64 * 1.5).sin()],
            contact_status: ContactStatus::Contact,
        }));
        assert!(
            !out.iter().any(|o| matches!(
                o,
                EngineOutput::StateChanged {
                    to: DetectorState::Candidate | DetectorState::Confirmed,
                    ..
                }
            )),
            "{context}"
        );
        for o in out {
            if let EngineOutput::EpochEmitted(ep) = o {
                epochs.push(ep);
            }
        }
    }
    epochs
}

#[test]
fn post_trigger_rapid_wake_preserves_pre_sleep_baseline_and_reconfirms_after_cooldown() {
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Calibrated, 70.0, 60.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    // Warmup + calm wake at 70.0 bpm (Calibrated Warmup = 20 epochs = 300 s, run to 480 s).
    let _ = push_calm_wake(&mut eng, 1, 480, 70.0, true);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Fall asleep down to 56.0 bpm -> Confirmed -> Expired -> Sleeping.
    let (_, conf_sec) = push_sleep_until_state(
        &mut eng,
        481,
        1400,
        70.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(eng.state(), DetectorState::Confirmed);
    let _ = push_sleep(&mut eng, conf_sec + 1, conf_sec + 30, 56.0, 56.0, true);
    eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: (conf_sec + 30) * 1000,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    // Stay in Sleeping at ~56.0 bpm so last_hr_bpm_60s is deep sleeping HR (~56.0 bpm).
    let _ = push_sleep(&mut eng, conf_sec + 31, conf_sec + 180, 56.0, 56.0, true);

    // Trigger PostTriggerRapidWake within the 15-minute Rapid Wake Window.
    let rapid_wake_sec = conf_sec + 181;
    let rapid_out = eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: rapid_wake_sec * 1000,
        outcome: GraceResult::PostTriggerRapidWake,
    }));
    assert_eq!(eng.state(), DetectorState::Monitoring);
    assert!(
        rapid_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { counted: true, .. }))
    );

    // Brief waking arousal around 61.5 bpm (inside mu_sleep + 2.0 = 62.0 sleep band) then
    // remaining cooldown at calm/low HR: must NOT wipe or seed baseline to ~56.0 bpm, must
    // unfreeze baseline when P(SleepNREM) < 0.30, and must suppress Candidate for full 15 min.
    let cd_end_sec = rapid_wake_sec + 885;
    let cd_epochs = feed_cooldown_1hz_and_assert_suppressed(
        &mut eng,
        rapid_wake_sec + 1,
        cd_end_sec,
        |sec| {
            let base = if sec <= rapid_wake_sec + 300 {
                61.5
            } else {
                58.0
            };
            base + 2.4 * (sec as f64 * 0.19).sin()
        },
        "15-min rapid-wake cooldown must suppress Candidate/Confirmed before 900 s",
    );

    assert!(
        cd_epochs.iter().all(|ep| ep.baseline_mu_hr >= 68.0),
        "PostTriggerRapidWake must retain pre-sleep ~70 bpm Quiet-Wake Baseline instead of pinning sleeping HR; min={:.2}",
        cd_epochs
            .iter()
            .map(|ep| ep.baseline_mu_hr)
            .fold(f64::INFINITY, f64::min)
    );
    assert!(
        cd_epochs.iter().any(|ep| !ep.baseline_frozen),
        "PostTriggerRapidWake must unfreeze Quiet-Wake Baseline when P(SleepNREM) < 0.30"
    );

    // Once the 15-min cooldown expires, subsequent sleep at 56.0 bpm must re-confirm reliably.
    let (_, conf2_sec) = push_sleep_until_state(
        &mut eng,
        cd_end_sec + 1,
        cd_end_sec + 900,
        58.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(
        eng.state(),
        DetectorState::Confirmed,
        "post-cooldown sleep must reliably re-confirm when pre-sleep baseline is preserved"
    );
    let _ = push_sleep(&mut eng, conf2_sec + 1, conf2_sec + 30, 56.0, 56.0, true);
    let genuine_sleep_ts = (conf2_sec + 30) * 1000;
    eng.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: genuine_sleep_ts,
        outcome: GraceResult::Expired,
    }));
    assert_eq!(eng.state(), DetectorState::Sleeping);

    let end_out = eng.force_close_session((conf2_sec + 60) * 1000, SessionEndReason::StreamEnded);
    let summary = extract_session_ended(&end_out);
    assert_eq!(summary.rapid_wake_fp_count, 1);
    assert_eq!(summary.fp_count, 1);
    assert_eq!(summary.grace_cancel_count, 0);
    assert_eq!(summary.sleeping_ts_ms, Some(genuine_sleep_ts));
    assert!(
        summary
            .pre_candidate_mu_hr
            .is_some_and(|mu| (68.0..=72.0).contains(&mu)),
        "expected preserved pre_candidate_mu_hr near 70 bpm, got {:?}",
        summary.pre_candidate_mu_hr
    );
}

#[test]
fn grace_cancelled_clears_inflated_baseline_and_reanchors_after_brief_movement() {
    // 1) Clearing stale inflated baseline without pinning a low last_hr_bpm_60s seed:
    //    Inflated Warmup at 75.0 bpm -> false Confirmed around 59.5 bpm -> Cancelled.
    //    Even if the first ~45 s of post-cancel HrPackets still linger near 60 bpm while waking
    //    up before settling at 72.0 bpm (72.0 > 1.15 * 60.2 = 69.2), baseline must NOT pin
    //    the 59.5 bpm seed and trap 72.0 bpm as a >15% spike.
    let mut eng_calm = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors {
            maturity: CalibrationMaturity::ColdStart,
            mu_sleep: Some(56.0),
            ..CalibrationPriors::cold_start()
        },
        wearable_floor: WearableFloor::default(),
    });
    eng_calm.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_calm, 1, 520, 75.0, true);
    let (_, conf1_sec) = push_sleep_until_state(
        &mut eng_calm,
        521,
        1400,
        75.0,
        59.5,
        true,
        DetectorState::Confirmed,
    );
    let _ = push_sleep(
        &mut eng_calm,
        conf1_sec + 1,
        conf1_sec + 45,
        59.5,
        59.5,
        true,
    );
    let cancel1_sec = conf1_sec + 46;
    let cancel1_out = eng_calm.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: cancel1_sec * 1000,
        outcome: GraceResult::Cancelled,
    }));
    assert_eq!(eng_calm.state(), DetectorState::Monitoring);
    assert!(
        cancel1_out
            .iter()
            .any(|o| matches!(o, EngineOutput::FalsePositiveRecorded { counted: true, .. }))
    );

    let post_cancel_eps = feed_cooldown_1hz_and_assert_suppressed(
        &mut eng_calm,
        cancel1_sec + 1,
        cancel1_sec + 885,
        |sec| {
            let base = if sec <= cancel1_sec + 45 { 60.0 } else { 72.0 };
            base + 0.35 * (sec as f64 * 0.4).sin()
        },
        "15-min cancel cooldown must suppress Candidate/Confirmed",
    );
    let last_calm_ep = post_cancel_eps.last().expect("post-cancel epoch");
    assert!(
        (70.5..=73.5).contains(&last_calm_ep.baseline_mu_hr),
        "Cancelled calm wake must rebuild baseline near 72.0 bpm without getting trapped at low seed; got {:.2}",
        last_calm_ep.baseline_mu_hr
    );
    assert!(
        !last_calm_ep.baseline_frozen,
        "Cancelled calm wake must keep Quiet-Wake Baseline unfrozen"
    );

    // Sleep-band epochs (57.0 bpm <= mu_sleep + 2.0 = 58.0) on flat slope must still be excluded.
    let ts_sb = (cancel1_sec + 886) * 1000;
    let sb_feat = make_candidate_features(57.0, -0.5, 0.0, 0.85, None);
    let sb_out = eng_calm.feed_epoch_features(ts_sb, sb_feat, false, 1.0, false);
    let sb_mu = first_emitted_epoch(&sb_out).baseline_mu_hr;
    assert!(
        (70.5..=73.5).contains(&sb_mu),
        "sleep-band epoch during/after cancel cooldown must remain excluded, got {sb_mu:.2}"
    );

    // 2) Brief post-cancel movement followed by calm wake during the 15-min cooldown:
    //    Inflated Warmup at 75.0 bpm -> false Confirmed around 62.0 bpm -> Cancelled.
    //    User moves briefly for 4.5 min around 84.0 bpm, then sits calmly at 68.0 bpm for 10.5 min.
    //    Quiet-Wake Baseline must exclude spikes/rising edges and re-anchor near 68.0 bpm rather
    //    than getting trapped at the 84.0 bpm movement peak, then confirm subsequent sleep at 56.0.
    let mut eng_move = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Learning, 70.0, 58.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    eng_move.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));
    let _ = push_calm_wake(&mut eng_move, 1, 520, 75.0, true);
    let (_, conf2_sec) = push_sleep_until_state(
        &mut eng_move,
        521,
        1400,
        75.0,
        62.0,
        true,
        DetectorState::Confirmed,
    );
    let _ = push_sleep(
        &mut eng_move,
        conf2_sec + 1,
        conf2_sec + 30,
        62.0,
        62.0,
        true,
    );
    let cancel2_sec = conf2_sec + 31;
    eng_move.handle_event(EngineEvent::GraceOutcome(GraceOutcome {
        ts_ms: cancel2_sec * 1000,
        outcome: GraceResult::Cancelled,
    }));
    assert_eq!(eng_move.state(), DetectorState::Monitoring);

    let move_end_sec = cancel2_sec + 270;
    let cd2_end_sec = cancel2_sec + 885;
    let move_cd_eps = feed_cooldown_1hz_and_assert_suppressed(
        &mut eng_move,
        cancel2_sec + 1,
        cd2_end_sec,
        |sec| {
            if sec <= move_end_sec {
                84.0 + 2.0 * (sec as f64 * 0.25).sin()
            } else {
                68.0 + 2.2 * (sec as f64 * 0.13).sin()
            }
        },
        "15-min cancel cooldown must suppress Candidate/Confirmed during movement + recovery",
    );
    let last_move_ep = move_cd_eps.last().expect("post-movement cooldown epoch");
    assert!(
        (66.5..=70.0).contains(&last_move_ep.baseline_mu_hr),
        "calm wake following brief post-cancel movement must re-anchor near 68.0 bpm, got {:.2}",
        last_move_ep.baseline_mu_hr
    );
    assert!(
        !last_move_ep.baseline_frozen,
        "calm wake following brief post-cancel movement must leave baseline unfrozen"
    );

    // After cooldown expires, genuine sleep onset at 56.0 bpm confirms reliably with pre_candidate_mu_hr ~ 68.0.
    let (_, conf3_sec) = push_sleep_until_state(
        &mut eng_move,
        cd2_end_sec + 1,
        cd2_end_sec + 1200,
        68.0,
        56.0,
        true,
        DetectorState::Confirmed,
    );
    assert_eq!(
        eng_move.state(),
        DetectorState::Confirmed,
        "post-cooldown sleep must confirm cleanly after Cancelled re-anchoring"
    );
    let end_out =
        eng_move.force_close_session((conf3_sec + 30) * 1000, SessionEndReason::StreamEnded);
    let summary = extract_session_ended(&end_out);
    assert_eq!(summary.grace_cancel_count, 1);
    assert_eq!(summary.fp_count, 1);
    assert_eq!(summary.rapid_wake_fp_count, 0);
    assert!(
        summary
            .pre_candidate_mu_hr
            .is_some_and(|mu| (66.5..=70.0).contains(&mu)),
        "expected re-anchored pre_candidate_mu_hr near 68 bpm, got {:?}",
        summary.pre_candidate_mu_hr
    );
}

#[test]
fn mid_session_animated_watching_resists_upward_baseline_drift_and_avoids_fp() {
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::ColdStart, 69.0, 62.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    // Ensure ColdStart with only mu_sleep (or pure ColdStart) resists 18 min animated watching.
    eng.update_calibration(
        CalibrationPriors {
            maturity: CalibrationMaturity::ColdStart,
            mu_sleep: Some(62.0),
            ..CalibrationPriors::cold_start()
        },
        WearableFloor::default(),
    );

    // 1. Warmup + initial calm wake (600 s at ~69.0 bpm).
    // 2. 18 min (601..=1680 s) mildly elevated animated watching (~75.5 bpm, < +15% of 69.0 = 79.35).
    // 3. Brief settling dip back to calm wake (1681..=1860 s at 65.5 bpm, then 1861..=2220 s at 69.0 bpm).
    let out = replay_1hz_bpm_stream(&mut eng, 2220, |sec| {
        let base = if sec <= 600 {
            69.0
        } else if sec <= 1680 {
            75.5
        } else if sec <= 1860 {
            65.5
        } else {
            69.0
        };
        base + 1.8 * (sec as f64 * 0.23).sin() + 0.6 * (sec as f64 * 0.51).cos()
    });

    assert!(
        !out.iter().any(|o| matches!(
            o,
            EngineOutput::StateChanged {
                to: DetectorState::Confirmed,
                ..
            }
        )),
        "18 min animated watching followed by calm-wake settling must not produce Confirmed FP"
    );

    let post_watching_mu = out
        .iter()
        .filter_map(|o| match o {
            EngineOutput::EpochEmitted(ep) if ep.ts_ms == 1_680_000 => Some(ep.baseline_mu_hr),
            _ => None,
        })
        .next()
        .expect("epoch at end of animated watching");
    assert!(
        post_watching_mu <= 71.0,
        "18 min mildly elevated animated watching must not flush calm 69 bpm epochs and inflate mu_hr; got {post_watching_mu:.2}"
    );
}

#[test]
fn monitoring_post_activity_recovery_purges_elevated_epochs_above_sleep_band() {
    // 1. Elevated Warmup/Monitoring baseline (74.0 bpm vs calibrated wake 69.0, mu_sleep 60.0),
    //    even after an earlier Candidate reset, must detect a sustained Monitoring ActiveWake
    //    burst (88 bpm) and purge elevated epochs back down toward calm wake (~69.0 bpm).
    let mut eng = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: calibrated_priors_for_guard(CalibrationMaturity::Learning, 69.0, 60.0, 2.0),
        wearable_floor: WearableFloor::default(),
    });
    eng.handle_event(EngineEvent::StreamState(StreamState {
        ts_ms: 0,
        status: StreamStatus::Streaming,
    }));

    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng, &mut ts, 32, 74.0, 0.0, 0.0, 1.0);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Trigger a brief Candidate entry and reset so candidate_seen is true before the burst.
    let dip = make_candidate_features(67.0, -3.5, -0.20, 0.40, None);
    eng.feed_epoch_features(ts, dip, false, 1.0, false);
    ts += 15_000;
    assert_eq!(eng.state(), DetectorState::Candidate);
    for _ in 0..2 {
        eng.feed_epoch_features(ts, candidate_sub_threshold_features(), false, 1.0, false);
        ts += 15_000;
    }
    assert_eq!(eng.state(), DetectorState::Monitoring);

    // Sustained ActiveWake burst (90 s = 6 epochs at 88 bpm, positive slope, high MAD) in Monitoring.
    let burst = make_candidate_features(88.0, 7.0, 2.5, 1.6, None);
    for _ in 0..6 {
        let out = eng.feed_epoch_features(ts, burst.clone(), false, 1.0, false);
        ts += 15_000;
        let ep = first_emitted_epoch(&out);
        assert!(ep.p_active_wake >= 0.50, "burst must enter ActiveWake");
    }

    // Waking recovery descent back to calm wake (69.0 bpm, waking local_mad_120s ~ 2.0 -> r_var ~ 1.0),
    // still well above sleep band (60.0 + 2.0 = 62.0).
    let mut last_mu = 74.0;
    for step in 0..16 {
        let hr = (76.0 - 0.5 * step as f64).max(69.0);
        let feat = make_candidate_features(hr, (hr - 74.0) / 2.0, -1.2, 1.1, None);
        let out = eng.feed_epoch_features(ts, feat, false, 1.0, false);
        ts += 15_000;
        last_mu = first_emitted_epoch(&out).baseline_mu_hr;
    }
    // Calm wake settling at 69.0 bpm for 2 min.
    let calm_eps = feed_flat_features_series(&mut eng, &mut ts, 8, 69.0, 0.0, 0.0, 1.0);
    last_mu = calm_eps.last().map_or(last_mu, |ep| ep.baseline_mu_hr);
    assert!(
        last_mu <= 70.5,
        "Monitoring post-activity recovery after ActiveWake burst must purge elevated 74 bpm epochs down toward 69 bpm; got {last_mu:.2}"
    );
}

#[test]
fn monitoring_post_activity_recovery_never_chases_into_sleep_band_or_n1_descent() {
    for (label, priors) in [
        (
            "cold_start_with_seed",
            CalibrationPriors {
                maturity: CalibrationMaturity::ColdStart,
                mu_sleep: Some(61.0),
                ..CalibrationPriors::cold_start()
            },
        ),
        ("pure_cold_start", CalibrationPriors::cold_start()),
    ] {
        let mut eng = SleepEngine::new(EngineConfig {
            detection: DetectionConfig::default(),
            priors,
            wearable_floor: WearableFloor::default(),
        });
        let out = replay_1hz_bpm_stream(&mut eng, 2400, |sec| {
            if sec <= 600 {
                // Warmup + calm wake at 68.0 bpm
                68.0 + 1.8 * (sec as f64 * 0.13).sin()
            } else if sec <= 750 {
                // Sustained ActiveWake burst in Monitoring (86.0 bpm for 2.5 min)
                86.0 + 2.2 * (sec as f64 * 0.25).sin()
            } else if sec <= 1050 {
                // Return to calm wake 68.0 bpm
                let frac = ((sec - 750) as f64 / 90.0).min(1.0);
                86.0 - 18.0 * frac + 1.8 * (sec as f64 * 0.17).sin()
            } else {
                // Genuine N1 -> N2 sleep descent 68.0 -> 58.0 bpm
                let mins = (sec - 1050) as f64 / 60.0;
                (68.0 - 0.8 * mins).max(58.0) + 0.35 * (sec as f64 * 0.4).sin()
            }
        });

        let min_mu = out
            .iter()
            .filter_map(|o| match o {
                EngineOutput::EpochEmitted(ep) if ep.ts_ms >= 600_000 => Some(ep.baseline_mu_hr),
                _ => None,
            })
            .fold(f64::INFINITY, f64::min);
        assert!(
            min_mu >= 65.5,
            "{label}: bounded Monitoring recovery must never chase N1 sleep descent downward; min baseline_mu_hr={min_mu:.2}"
        );
        assert!(
            out.iter().any(|o| matches!(
                o,
                EngineOutput::StateChanged {
                    to: DetectorState::Confirmed,
                    ..
                }
            )),
            "{label}: genuine N1->N2 sleep after Monitoring ActiveWake burst must still confirm"
        );
    }
}

#[test]
fn post_active_wake_stabilization_blocks_acute_vagal_rebound_but_allows_post_spike_sleep() {
    // 1. Acute vagal rebound dip immediately after a sustained ActiveWake surge subsides
    //    must be blocked from entering Candidate for ~2 min (8 epochs).
    let mut eng = default_engine();
    let mut ts = 15_000_i64;
    feed_flat_features_series(&mut eng, &mut ts, 32, 68.0, 0.0, 0.0, 1.0);
    assert_eq!(eng.state(), DetectorState::Monitoring);

    let burst = make_candidate_features(88.0, 10.0, 2.5, 1.6, None);
    for _ in 0..6 {
        let out = eng.feed_epoch_features(ts, burst.clone(), false, 1.0, false);
        ts += 15_000;
        assert!(first_emitted_epoch(&out).p_active_wake >= 0.50);
    }

    // Surge subsides; acute vagal rebound dip yields high p_sleep immediately.
    // First 6 epochs (90 s < 2 min) must stay in Monitoring rather than entering Candidate.
    let rebound = make_candidate_features(61.0, -3.5, -0.20, 0.40, None);
    for step in 0..6 {
        let out = eng.feed_epoch_features(ts, rebound.clone(), false, 1.0, false);
        ts += 15_000;
        let ep = first_emitted_epoch(&out);
        if step >= 1 {
            assert!(
                ep.p_sleep >= 0.85,
                "precondition: acute rebound epoch {step} has p_sleep >= 0.85, got {}",
                ep.p_sleep
            );
        }
        assert_eq!(
            eng.state(),
            DetectorState::Monitoring,
            "post-ActiveWake stabilization must block Candidate entry during first ~2 min (step={step})"
        );
    }

    // 2. EveningActiveSpikeThenSleep (1 Hz trace with immediate post-spike N1->N2 descent)
    //    still confirms cleanly within normal latency bounds.
    let mut eng_sleep = default_engine();
    let out_sleep = replay_1hz_bpm_stream(&mut eng_sleep, 2100, |sec| {
        if sec <= 600 {
            68.0 + 1.6 * (sec as f64 * 0.13).sin()
        } else if sec <= 780 {
            86.0 + 2.0 * (sec as f64 * 0.25).sin()
        } else if sec <= 900 {
            // 2-min transition from 86 back to 68
            let frac = (sec - 780) as f64 / 120.0;
            86.0 - 18.0 * frac + 1.4 * (sec as f64 * 0.19).sin()
        } else {
            // Immediate N1 -> N2 sleep onset starting at sec 901
            let mins = (sec - 900) as f64 / 60.0;
            (68.0 - 1.2 * mins).max(58.0) + 0.35 * (sec as f64 * 0.4).sin()
        }
    });
    let confirmed_ts = out_sleep
        .iter()
        .find_map(|o| match o {
            EngineOutput::StateChanged {
                ts_ms,
                to: DetectorState::Confirmed,
                ..
            } => Some(*ts_ms),
            _ => None,
        })
        .expect("immediate post-spike sleep onset must confirm");
    let latency_min = (confirmed_ts - 900_000) as f64 / 60_000.0;
    assert!(
        latency_min <= 14.0,
        "post-ActiveWake stabilization must keep post-spike sleep latency bounded (<= 14 min); got {latency_min:.2} min"
    );
}
