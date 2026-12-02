mod common;

use bpmute::calibration::{
    BoundaryReason, CALIBRATION_ALGORITHM_VERSION, CalibrationBoundaryRecord, CalibrationFolder,
    CalibrationState, DismissedShift, FeedbackVerdict, LedgerRecomputeInput, SessionFeedbackRecord,
    SessionLedgerRecord, SessionReplayInput, ShiftDirection, WearableSeedMeta,
    recompute_calibration,
};
use bpmute::config::{DetectionConfig, PowerAction, Sensitivity};
use bpmute::sleep_engine::{
    CalibrationMaturity, CalibrationPriors, EngineConfig, EngineOutput, Epoch, SessionEndReason,
    SleepEngine, WearableFloor,
};
use common::synthetic::{Phenotype, StageKind, generate_paired_trace};

fn make_clean_session(
    idx: usize,
    wearable_id: &str,
    warmup_mu_hr: f64,
    sleep_mu_hr: f64,
    sleep_hr_var_ratio: f64,
) -> SessionReplayInput {
    let day_ms = 86_400_000_i64;
    let start_ts_ms = (idx as i64 + 1) * day_ms;
    let delta = sleep_mu_hr - warmup_mu_hr;
    SessionReplayInput {
        session: SessionLedgerRecord {
            id: format!("01900000-0000-7000-8000-{idx:012}"),
            wearable_id: wearable_id.to_string(),
            start_ts_ms,
            end_ts_ms: start_ts_ms + 3_600_000,
            end_reason: SessionEndReason::SustainedWakefulness,
            detection_sensitivity: Sensitivity::Balanced,
            had_rr: true,
            warmup_mu_hr: Some(warmup_mu_hr),
            warmup_sigma_hr: Some(2.4),
            warmup_ln_rmssd: Some(3.45),
            pre_candidate_mu_hr: None,
            pre_candidate_sigma_hr: None,
            pre_candidate_ln_rmssd: None,
            onset_candidate_ts_ms: Some(start_ts_ms + 900_000),
            onset_confirmed_ts_ms: Some(start_ts_ms + 1_080_000),
            sleeping_ts_ms: Some(start_ts_ms + 1_110_000),
            sleep_mu_hr: Some(sleep_mu_hr),
            onset_hr_bpm: Some(sleep_mu_hr + 0.5),
            delta_hr_onset: Some(delta),
            sleep_ln_rmssd: Some(3.75),
            sleep_hr_var_ratio: Some(sleep_hr_var_ratio),
            typical_sqi: Some(0.96),
            post_trigger_sleep_sec: 1_800,
            trigger_power_action: PowerAction::None,
            rapid_resume_within_5m: false,
            grace_cancel_count: 0,
            rapid_wake_fp_count: 0,
            snooze_count: 0,
            auto_anomalous: false,
            epochs_count: 240,
            raw_samples_count: 3_600,
        },
        feedback: None,
        epochs: Vec::new(),
        wearable_supports_rr: true,
        wearable_supports_contact: true,
    }
}

fn run_synthetic_epochs(phenotype: Phenotype) -> (Vec<Epoch>, i64) {
    let trace = generate_paired_trace(
        777,
        phenotype,
        &[
            StageKind::QuietWake { duration_sec: 900 },
            StageKind::N1Onset { duration_sec: 420 },
            StageKind::N2Sleep {
                duration_sec: 1_200,
            },
        ],
    );
    let mut engine = SleepEngine::new(EngineConfig {
        detection: DetectionConfig::default(),
        priors: CalibrationPriors::cold_start(),
        wearable_floor: WearableFloor::default(),
    });
    let mut epochs = Vec::new();
    for ev in &trace.bpm_rr {
        for out in engine.handle_event(ev.clone()) {
            if let EngineOutput::EpochEmitted(ep) = out {
                epochs.push(ep);
            }
        }
    }
    let onset_ts = trace.onset_sec.unwrap_or(900) * 1000;
    (epochs, onset_ts)
}

fn assert_state_bitwise_eq(a: &CalibrationState, b: &CalibrationState) {
    assert_eq!(a.algorithm_version, b.algorithm_version);
    assert_eq!(a.maturity, b.maturity);
    assert_eq!(a.valid_sessions, b.valid_sessions);
    assert_eq!(a.quarantined_sessions, b.quarantined_sessions);
    assert_eq!(a.mu_wake.map(f64::to_bits), b.mu_wake.map(f64::to_bits));
    assert_eq!(
        a.sigma_wake.map(f64::to_bits),
        b.sigma_wake.map(f64::to_bits)
    );
    assert_eq!(
        a.wake_median.map(f64::to_bits),
        b.wake_median.map(f64::to_bits)
    );
    assert_eq!(
        a.wake_mad_s.map(f64::to_bits),
        b.wake_mad_s.map(f64::to_bits)
    );
    assert_eq!(a.mu_sleep.map(f64::to_bits), b.mu_sleep.map(f64::to_bits));
    assert_eq!(
        a.delta_hr_onset.map(f64::to_bits),
        b.delta_hr_onset.map(f64::to_bits)
    );
    assert_eq!(
        a.mu_ln_rmssd_sleep.map(f64::to_bits),
        b.mu_ln_rmssd_sleep.map(f64::to_bits)
    );
    assert_eq!(
        a.tau_p_sleep_offset.to_bits(),
        b.tau_p_sleep_offset.to_bits()
    );
    assert_eq!(a.dwell_adjust_sec, b.dwell_adjust_sec);
    assert_eq!(
        a.day1_seed_sleep_hr.map(f64::to_bits),
        b.day1_seed_sleep_hr.map(f64::to_bits)
    );
    assert_eq!(a.active_boundary_id, b.active_boundary_id);
    assert_eq!(a.active_boundary_ts_ms, b.active_boundary_ts_ms);
    assert_eq!(a.consecutive_anomaly_count, b.consecutive_anomaly_count);
    assert_eq!(
        a.consecutive_anomaly_direction,
        b.consecutive_anomaly_direction
    );
    assert_eq!(a.pending_shift_alert, b.pending_shift_alert);
    assert_eq!(a.wearables.len(), b.wearables.len());
    for (k, wa) in &a.wearables {
        let wb = b.wearables.get(k).expect("wearable keys must match");
        assert_eq!(wa.wearable_id, wb.wearable_id);
        assert_eq!(wa.hr_var_floor.to_bits(), wb.hr_var_floor.to_bits());
        assert_eq!(wa.supports_rr, wb.supports_rr);
        assert_eq!(wa.supports_contact, wb.supports_contact);
        assert_eq!(
            wa.typical_sqi.map(f64::to_bits),
            wb.typical_sqi.map(f64::to_bits)
        );
        assert_eq!(wa.sessions_count, wb.sessions_count);
    }
}

#[test]
fn maturity_progression_day1_seed_and_10_session_convergence() {
    let w_id = "wearable-ppg";
    let wearables = vec![WearableSeedMeta {
        wearable_id: w_id.to_string(),
        supports_rr: true,
        supports_contact: true,
    }];

    // Day-1 seeded ColdStart: seed 56.0 -> onset prior = 58.5 (+2.5 bpm nadir offset).
    let seeded_empty = recompute_calibration(&LedgerRecomputeInput {
        day1_seed_sleep_hr: Some(56.0),
        wearables: wearables.clone(),
        ..Default::default()
    });
    assert_eq!(
        seeded_empty.algorithm_version,
        CALIBRATION_ALGORITHM_VERSION
    );
    assert_eq!(seeded_empty.maturity, CalibrationMaturity::ColdStart);
    assert_eq!(seeded_empty.valid_sessions, 0);
    assert_eq!(seeded_empty.mu_sleep, Some(58.5));

    // Check tier transitions 0..=2 ColdStart -> 3..=6 Learning -> 7+ Calibrated,
    // and MAD quarantine activation at 5 clean sessions.
    let mut sessions = Vec::new();
    for i in 0..10 {
        // Alternate slight realistic nightly jitter around true mu_sleep = 58.5 bpm
        let jitter = if i % 2 == 0 { 0.4 } else { -0.4 };
        sessions.push(make_clean_session(
            i,
            w_id,
            66.0 + jitter * 0.5,
            58.5 + jitter,
            0.28,
        ));
    }

    let after_2 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: sessions[..2].to_vec(),
        ..Default::default()
    });
    assert_eq!(after_2.maturity, CalibrationMaturity::ColdStart);
    assert_eq!(after_2.valid_sessions, 2);
    assert!(after_2.wake_mad_s.is_none());

    let after_4 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: sessions[..4].to_vec(),
        ..Default::default()
    });
    assert_eq!(after_4.maturity, CalibrationMaturity::Learning);
    assert_eq!(after_4.valid_sessions, 4);
    assert!(
        after_4.wake_mad_s.is_none(),
        "MAD quarantine must not activate before 5 clean sessions"
    );

    let after_5 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: sessions[..5].to_vec(),
        ..Default::default()
    });
    assert_eq!(after_5.maturity, CalibrationMaturity::Learning);
    assert!(
        after_5.wake_mad_s.is_some(),
        "MAD quarantine activates at 5 clean sessions"
    );

    let after_7 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: sessions[..7].to_vec(),
        ..Default::default()
    });
    assert_eq!(after_7.maturity, CalibrationMaturity::Calibrated);
    assert_eq!(after_7.valid_sessions, 7);

    // Convergence <= 1.0 bpm after 10 clean sessions across unseeded & seeded low/typical/high RHR phenotypes.
    for (wake, true_sleep, seed) in [
        (48.0, 42.0, None),
        (66.0, 58.5, None),
        (82.0, 73.0, None),
        (66.0, 58.5, Some(56.0)),
    ] {
        let pheno_sessions: Vec<SessionReplayInput> = (0..10)
            .map(|i| {
                let jitter = ((i % 3) as f64 - 1.0) * 0.5;
                make_clean_session(i, w_id, wake + jitter * 0.4, true_sleep + jitter, 0.25)
            })
            .collect();
        let st = recompute_calibration(&LedgerRecomputeInput {
            day1_seed_sleep_hr: seed,
            wearables: wearables.clone(),
            sessions: pheno_sessions,
            ..Default::default()
        });
        assert_eq!(st.maturity, CalibrationMaturity::Calibrated);
        let mu_sleep = st.mu_sleep.expect("mu_sleep learned");
        assert!(
            (mu_sleep - true_sleep).abs() <= 1.0,
            "expected <= 1.0 bpm convergence to {true_sleep}, got {mu_sleep}"
        );
    }
}

#[test]
fn feedback_weight_matrix_suspend_cancel_snooze_and_manual_overrides() {
    let w_id = "wearable-1";
    let wearables = vec![WearableSeedMeta {
        wearable_id: w_id.to_string(),
        supports_rr: true,
        supports_contact: true,
    }];

    // Baseline 2 clean sessions -> mu_sleep = 58.0, mu_wake = 66.0.
    let s0 = make_clean_session(0, w_id, 66.0, 58.0, 0.25);
    let s1 = make_clean_session(1, w_id, 66.0, 58.0, 0.25);
    let base_2 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone()],
        ..Default::default()
    });
    assert_eq!(base_2.mu_sleep, Some(58.0));

    // 1) Uncancelled Suspend/PowerOff (w = 0.35): updates waking baseline and onset drop ONLY, NOT mu_sleep!
    let mut s_suspend = make_clean_session(2, w_id, 68.0, 50.0, 0.25);
    s_suspend.session.end_reason = SessionEndReason::HostSuspend;
    s_suspend.session.trigger_power_action = PowerAction::Suspend;
    s_suspend.session.post_trigger_sleep_sec = 0;
    s_suspend.session.sleep_mu_hr = None;
    s_suspend.session.onset_hr_bpm = Some(60.0);
    s_suspend.session.delta_hr_onset = Some(-8.0);
    let after_suspend = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone(), s_suspend],
        ..Default::default()
    });
    assert_eq!(after_suspend.valid_sessions, 3);
    assert_eq!(
        after_suspend.mu_sleep.unwrap().to_bits(),
        base_2.mu_sleep.unwrap().to_bits(),
        "uncancelled Suspend/PowerOff must NOT update mu_sleep"
    );
    assert!(
        after_suspend.mu_wake.unwrap() > base_2.mu_wake.unwrap(),
        "Suspend/PowerOff updates mu_wake"
    );
    assert_ne!(
        after_suspend.delta_hr_onset.map(f64::to_bits),
        base_2.delta_hr_onset.map(f64::to_bits),
        "Suspend/PowerOff updates delta_hr_onset"
    );

    // 2) Grace cancel & < 5 min rapid resume: bounded FP tightening capped at 1 per session,
    //    excluded from mu_sleep; Snooze carries zero penalty!
    let mut s_snooze = make_clean_session(2, w_id, 66.0, 58.0, 0.25);
    s_snooze.session.snooze_count = 3;
    let after_snooze = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone(), s_snooze],
        ..Default::default()
    });
    assert_eq!(after_snooze.tau_p_sleep_offset, 0.0);
    assert_eq!(after_snooze.dwell_adjust_sec, 0);

    let mut s_single_cancel = make_clean_session(2, w_id, 66.0, 48.0, 0.25);
    s_single_cancel.session.grace_cancel_count = 1;
    s_single_cancel.session.post_trigger_sleep_sec = 0;
    let mut s_multi_cancel = s_single_cancel.clone();
    s_multi_cancel.session.grace_cancel_count = 4;
    s_multi_cancel.session.rapid_wake_fp_count = 2;
    s_multi_cancel.session.rapid_resume_within_5m = true;
    let after_one_cancel = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone(), s_single_cancel],
        ..Default::default()
    });
    let after_multi_cancel = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone(), s_multi_cancel],
        ..Default::default()
    });
    assert!(after_one_cancel.tau_p_sleep_offset > 0.0);
    assert!(after_one_cancel.dwell_adjust_sec > 0);
    assert_state_bitwise_eq(&after_one_cancel, &after_multi_cancel);
    assert_eq!(
        after_one_cancel.mu_sleep.unwrap().to_bits(),
        base_2.mu_sleep.unwrap().to_bits(),
        "FP session must be excluded from sleeping-HR estimation"
    );

    // 3) Manual avg_sleep_hr (w = 2.0 + 2.5 bpm nadir offset) outweighs single implicit session (w = 0.5)
    let mut s_manual_hr = make_clean_session(2, w_id, 66.0, 58.0, 0.25);
    s_manual_hr.feedback = Some(SessionFeedbackRecord {
        id: "fb-1".to_string(),
        session_id: s_manual_hr.session.id.clone(),
        verdict: None,
        manual_onset_ts_ms: None,
        manual_avg_sleep_hr: Some(50.0), // +2.5 nadir offset => 52.5 onset sleep HR
        notes: None,
        updated_at_ms: 100,
    });
    let after_manual_hr = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![s0.clone(), s1.clone(), s_manual_hr],
        ..Default::default()
    });
    // Base had w = 1.0 at 58.0; manual adds w = 2.0 at 52.5 => (58.0 + 2*52.5)/3 = 54.333...
    assert!(
        (after_manual_hr.mu_sleep.unwrap() - 54.333_333).abs() < 0.2,
        "expected manual avg sleep HR weight ~2.0 with +2.5 nadir offset, got {:?}",
        after_manual_hr.mu_sleep
    );

    // 4) Manual Wearable-app onset timestamp replayed against stored 15 s Epochs + missed_sleep verdict
    let (epochs, true_onset_ms) = run_synthetic_epochs(Phenotype::athletic_low_rhr());
    let mut s_missed = make_clean_session(2, w_id, 50.0, 44.0, 0.20);
    s_missed.session.start_ts_ms = epochs.first().unwrap().ts_ms;
    s_missed.session.end_ts_ms = epochs.last().unwrap().ts_ms;
    s_missed.session.warmup_mu_hr = Some(50.0);
    s_missed.session.onset_confirmed_ts_ms = None;
    s_missed.session.sleeping_ts_ms = None;
    s_missed.session.sleep_mu_hr = None;
    s_missed.session.post_trigger_sleep_sec = 0;
    s_missed.epochs = epochs;
    s_missed.feedback = Some(SessionFeedbackRecord {
        id: "fb-2".to_string(),
        session_id: s_missed.session.id.clone(),
        verdict: Some(FeedbackVerdict::MissedSleep),
        manual_onset_ts_ms: Some(true_onset_ms),
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 200,
    });
    let after_onset_replay = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions: vec![s0, s1, s_missed],
        ..Default::default()
    });
    assert_eq!(after_onset_replay.valid_sessions, 3);
    assert!(
        after_onset_replay.tau_p_sleep_offset < 0.0,
        "missed_sleep verdict should gently loosen tau_p_sleep_offset"
    );
    assert!(
        after_onset_replay.mu_sleep.unwrap() < base_2.mu_sleep.unwrap(),
        "replaying Wearable-app onset against athletic 15s Epochs should pull mu_sleep down"
    );
}

#[test]
fn mad_quarantine_zero_drift_persistent_shift_boundary_and_dismissal() {
    let w_id = "wearable-1";
    let wearables = vec![WearableSeedMeta {
        wearable_id: w_id.to_string(),
        supports_rr: true,
        supports_contact: true,
    }];

    // 5 clean sessions at mu_wake = 65.0 (+/- 0.8), mu_sleep = 58.0
    let mut clean: Vec<SessionReplayInput> = (0..5)
        .map(|i| {
            let jitter = match i % 3 {
                0 => -0.8,
                1 => 0.0,
                _ => 0.8,
            };
            make_clean_session(i, w_id, 65.0 + jitter, 58.0 + jitter, 0.25)
        })
        .collect();
    let baseline_5 = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: clean.clone(),
        ..Default::default()
    });
    assert_eq!(baseline_5.valid_sessions, 5);
    assert!(baseline_5.wake_mad_s.is_some());

    // Add 1..=4 fever/alcohol Anomalous Sessions (+12 bpm => > 2.5 S) -> EXACT 0.0 drift!
    for k in 1..=4 {
        let mut with_anomalies = clean.clone();
        for j in 0..k {
            with_anomalies.push(make_clean_session(5 + j, w_id, 78.0, 71.0, 0.25));
        }
        let st = recompute_calibration(&LedgerRecomputeInput {
            wearables: wearables.clone(),
            sessions: with_anomalies,
            ..Default::default()
        });
        assert_eq!(st.valid_sessions, 5);
        assert_eq!(st.quarantined_sessions, k as u32);
        assert_eq!(
            st.mu_wake.unwrap().to_bits(),
            baseline_5.mu_wake.unwrap().to_bits(),
            "exact 0.0 drift across {k} quarantined sessions"
        );
        assert_eq!(
            st.mu_sleep.unwrap().to_bits(),
            baseline_5.mu_sleep.unwrap().to_bits()
        );
        assert!(
            st.pending_shift_alert.is_none(),
            "shift prompt must not trigger before 5th consecutive same-direction anomaly"
        );
    }

    // Opposite-direction anomaly in streak resets same-direction counter
    let mut mixed_streak = clean.clone();
    for j in 0..4 {
        mixed_streak.push(make_clean_session(5 + j, w_id, 78.0, 71.0, 0.25));
    }
    mixed_streak.push(make_clean_session(9, w_id, 52.0, 45.0, 0.25)); // opposite (Lower)
    let st_mixed = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: mixed_streak,
        ..Default::default()
    });
    assert!(st_mixed.pending_shift_alert.is_none());
    assert_eq!(st_mixed.consecutive_anomaly_count, 1);
    assert_eq!(
        st_mixed.consecutive_anomaly_direction,
        Some(ShiftDirection::Lower)
    );

    // 5th consecutive Higher anomaly triggers persistent-shift prompt anchored at session #5
    for j in 0..5 {
        clean.push(make_clean_session(5 + j, w_id, 78.0, 71.0, 0.14));
    }
    let st_5th = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: clean.clone(),
        ..Default::default()
    });
    let alert = st_5th
        .pending_shift_alert
        .as_ref()
        .expect("5th consecutive same-direction shift must trigger prompt");
    assert_eq!(alert.direction, ShiftDirection::Higher);
    assert_eq!(alert.session_count, 5);
    assert_eq!(alert.first_session_id, clean[5].session.id);
    assert_eq!(
        alert.first_session_start_ts_ms,
        clean[5].session.start_ts_ms
    );

    // Keep ignoring (dismiss) suppresses the alert without drifting old baseline even on 6th session
    let mut with_6th = clean.clone();
    with_6th.push(make_clean_session(10, w_id, 78.0, 71.0, 0.14));
    let dismissed = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: with_6th,
        dismissed_shift: Some(DismissedShift {
            anchor_ts_ms: alert.first_session_start_ts_ms,
            direction: ShiftDirection::Higher,
        }),
        ..Default::default()
    });
    assert!(dismissed.pending_shift_alert.is_none());
    assert_eq!(
        dismissed.mu_wake.unwrap().to_bits(),
        baseline_5.mu_wake.unwrap().to_bits()
    );

    // Accept new baseline inserts CalibrationBoundary right before the 5 shifted sessions,
    // clears their quarantine, folds them cleanly, and preserves per-Wearable hr_var_floor!
    let boundary = CalibrationBoundaryRecord {
        id: "boundary-1".to_string(),
        effective_ts_ms: alert.first_session_start_ts_ms,
        reason: BoundaryReason::PersistentShift,
        seed_sleep_hr: None,
        reset_floors: false,
        created_at_ms: 999_999,
        reverted_at_ms: None,
    };
    let accepted = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        boundaries: vec![boundary.clone()],
        sessions: clean.clone(),
        ..Default::default()
    });
    assert!(accepted.pending_shift_alert.is_none());
    assert_eq!(accepted.valid_sessions, 5);
    assert_eq!(accepted.quarantined_sessions, 0);
    assert!((accepted.mu_wake.unwrap() - 78.0).abs() <= 0.1);
    assert!((accepted.mu_sleep.unwrap() - 71.0).abs() <= 0.1);
    assert_eq!(
        accepted.wearables[w_id].sessions_count, 10,
        "Wearable floor history must be preserved across non-floor-reset CalibrationBoundary"
    );

    // Reverting the CalibrationBoundary restores the pre-boundary state bit-for-bit
    let mut reverted_boundary = boundary;
    reverted_boundary.reverted_at_ms = Some(1_000_000);
    let reverted = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        boundaries: vec![reverted_boundary],
        sessions: clean,
        ..Default::default()
    });
    assert_state_bitwise_eq(&reverted, &st_5th);
}

#[test]
fn hybrid_wearable_scoping_and_bitwise_round_trip_determinism() {
    let wrist_ppg = "wearable-gt5";
    let chest_strap = "wearable-h10";
    let wearables = vec![
        WearableSeedMeta {
            wearable_id: wrist_ppg.to_string(),
            supports_rr: false,
            supports_contact: true,
        },
        WearableSeedMeta {
            wearable_id: chest_strap.to_string(),
            supports_rr: true,
            supports_contact: true,
        },
    ];

    // 4 noisy wrist PPG sessions + 4 quiet chest strap sessions on the same user
    let mut sessions = Vec::new();
    for i in 0..4 {
        let mut s = make_clean_session(i, wrist_ppg, 64.0, 57.0, 0.55);
        s.session.had_rr = false;
        s.wearable_supports_rr = false;
        s.session.typical_sqi = Some(0.86);
        sessions.push(s);
    }
    for i in 4..8 {
        let mut s = make_clean_session(i, chest_strap, 64.0, 57.0, 0.10);
        s.session.had_rr = true;
        s.wearable_supports_rr = true;
        s.session.typical_sqi = Some(0.99);
        sessions.push(s);
    }

    let st = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: sessions.clone(),
        ..Default::default()
    });

    // Personal physiological state is shared across Wearables (4 + 4 = 8 -> Calibrated!)
    assert_eq!(st.maturity, CalibrationMaturity::Calibrated);
    assert_eq!(st.valid_sessions, 8);
    assert!((st.mu_sleep.unwrap() - 57.0).abs() <= 0.2);

    // Per-Wearable floors and SQI remain strictly isolated
    let w_ppg = &st.wearables[wrist_ppg];
    let w_h10 = &st.wearables[chest_strap];
    assert!(
        w_ppg.hr_var_floor > 0.35,
        "noisy optical PPG should raise floor, got {}",
        w_ppg.hr_var_floor
    );
    assert!(
        w_h10.hr_var_floor < 0.20,
        "clean ECG chest strap should stay low and isolated, got {}",
        w_h10.hr_var_floor
    );
    assert!(!w_ppg.supports_rr);
    assert!(w_h10.supports_rr);
    assert!((w_ppg.typical_sqi.unwrap() - 0.86).abs() < 0.02);
    assert!((w_h10.typical_sqi.unwrap() - 0.99).abs() < 0.02);

    // Bit-for-bit incremental close == scratch recompute (even with reversed input order for scratch)
    let mut folder = CalibrationFolder::new(None, &[], None, &wearables);
    for s in &sessions {
        folder.fold_session(s);
    }
    let incremental = folder.finish();

    let mut reversed_sessions = sessions.clone();
    reversed_sessions.reverse();
    let scratch_unsorted = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: reversed_sessions,
        ..Default::default()
    });
    assert_state_bitwise_eq(&incremental, &scratch_unsorted);

    // Bit-for-bit edit + revert invariance
    let mut edited_sessions = sessions.clone();
    edited_sessions[3].feedback = Some(SessionFeedbackRecord {
        id: "fb-temp".to_string(),
        session_id: edited_sessions[3].session.id.clone(),
        verdict: Some(FeedbackVerdict::AnomalousExclude),
        manual_onset_ts_ms: None,
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 500,
    });
    let edited = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: edited_sessions.clone(),
        ..Default::default()
    });
    assert_ne!(edited.valid_sessions, st.valid_sessions);

    edited_sessions[3].feedback = None;
    let reverted = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions: edited_sessions,
        ..Default::default()
    });
    assert_state_bitwise_eq(&st, &reverted);
}

#[test]
fn worked_example_eb_ewma_huber_and_low_sqi_onset_evidence() {
    use bpmute::sleep_engine::EpochFeatures;

    let wearables = vec![WearableSeedMeta {
        wearable_id: "w-1".to_string(),
        supports_rr: true,
        supports_contact: true,
    }];
    let day_ms = 86_400_000_i64;
    let mut sessions = Vec::new();
    for idx in 0..6 {
        let start_ts_ms = (idx as i64 + 1) * day_ms;
        sessions.push(SessionReplayInput {
            session: SessionLedgerRecord {
                id: format!("01900000-0000-7000-8000-{idx:012}"),
                wearable_id: "w-1".to_string(),
                start_ts_ms,
                end_ts_ms: start_ts_ms + 3_600_000,
                end_reason: SessionEndReason::HostSuspend,
                detection_sensitivity: Sensitivity::Balanced,
                had_rr: true,
                warmup_mu_hr: Some(70.0),
                warmup_sigma_hr: Some(2.4),
                warmup_ln_rmssd: Some(3.45),
                pre_candidate_mu_hr: None,
                pre_candidate_sigma_hr: None,
                pre_candidate_ln_rmssd: None,
                onset_candidate_ts_ms: Some(start_ts_ms + 900_000),
                onset_confirmed_ts_ms: Some(start_ts_ms + 1_080_000),
                sleeping_ts_ms: Some(start_ts_ms + 1_110_000),
                sleep_mu_hr: None,
                onset_hr_bpm: Some(64.0),
                delta_hr_onset: Some(-6.0),
                sleep_ln_rmssd: None,
                sleep_hr_var_ratio: Some(0.30),
                typical_sqi: Some(0.95),
                post_trigger_sleep_sec: 0,
                trigger_power_action: PowerAction::Suspend,
                rapid_resume_within_5m: false,
                grace_cancel_count: 0,
                rapid_wake_fp_count: 0,
                snooze_count: 0,
                auto_anomalous: false,
                epochs_count: 100,
                raw_samples_count: 1_500,
            },
            feedback: None,
            epochs: Vec::new(),
            wearable_supports_rr: true,
            wearable_supports_contact: true,
        });
    }

    // First 6 HostSuspend sessions (EB phase with Day-1 seed 55.0 -> 57.5):
    // prior_delta = -0.08 * 70.0 = -5.6, kappa_0 = 4.0, total_w = 6 * 0.35 = 2.1
    // delta_hr_onset = (4.0 * (-5.6) + 2.1 * (-6.0)) / 6.1 = -35.0 / 6.1
    let after_6 = recompute_calibration(&LedgerRecomputeInput {
        day1_seed_sleep_hr: Some(55.0),
        wearables: wearables.clone(),
        sessions: sessions.clone(),
        ..Default::default()
    });
    assert_eq!(after_6.valid_sessions, 6);
    assert_eq!(after_6.maturity, CalibrationMaturity::Learning);
    assert!((after_6.mu_sleep.unwrap() - 57.5).abs() < 1e-12);
    assert!((after_6.delta_hr_onset.unwrap() - (-35.0 / 6.1)).abs() < 1e-12);

    // 7th session enters EWMA (valid_sessions == 6 -> 7) with manual_avg_sleep_hr = 52.0 (obs = 54.5).
    // scale_s = 2.0 (floored MAD) => huber_hr_delta = 4.0, alpha = 0.25.
    // mu_sleep: 57.5 + 0.25 * (54.5 - 57.5) = 56.75 (unclipped).
    // delta_hr_onset: diff = -15.5 - (-35/6.1) = -9.762... => Huber-clipped to -4.0 => prev - 1.0.
    let mut s7 = sessions[0].clone();
    s7.session.id = "01900000-0000-7000-8000-000000000006".to_string();
    s7.session.start_ts_ms = 7 * day_ms;
    s7.session.end_ts_ms = 7 * day_ms + 3_600_000;
    s7.session.end_reason = SessionEndReason::SustainedWakefulness;
    s7.session.trigger_power_action = PowerAction::None;
    s7.session.post_trigger_sleep_sec = 0;
    s7.session.onset_hr_bpm = None;
    s7.session.delta_hr_onset = None;
    s7.feedback = Some(SessionFeedbackRecord {
        id: "fb-7".to_string(),
        session_id: s7.session.id.clone(),
        verdict: None,
        manual_onset_ts_ms: None,
        manual_avg_sleep_hr: Some(52.0),
        notes: None,
        updated_at_ms: 1_000,
    });
    sessions.push(s7);

    let after_7_seeded = recompute_calibration(&LedgerRecomputeInput {
        day1_seed_sleep_hr: Some(55.0),
        wearables: wearables.clone(),
        sessions: sessions.clone(),
        ..Default::default()
    });
    assert_eq!(after_7_seeded.valid_sessions, 7);
    assert_eq!(after_7_seeded.maturity, CalibrationMaturity::Calibrated);
    assert!((after_7_seeded.mu_sleep.unwrap() - 56.75).abs() < 1e-12);
    assert!((after_7_seeded.delta_hr_onset.unwrap() - ((-35.0 / 6.1) - 1.0)).abs() < 1e-12);

    // Without Day-1 seed, mu_sleep was None across the 6 HostSuspend sessions and initializes cleanly via seed on the 7th EWMA session.
    let after_7_unseeded = recompute_calibration(&LedgerRecomputeInput {
        day1_seed_sleep_hr: None,
        wearables: wearables.clone(),
        sessions,
        ..Default::default()
    });
    assert!((after_7_unseeded.mu_sleep.unwrap() - 54.5).abs() < 1e-12);

    // Manual onset epoch extraction: low-SQI (hrv_valid=false, !accumulators_frozen) still extracts BPM, leaving ln_rmssd=None;
    // all-frozen epochs yield no onset evidence and only apply the -0.005 manual onset tau nudge.
    let make_ep = |ts_ms: i64, hr: f64, frozen: bool, hrv_valid: bool| Epoch {
        session_index: 1,
        ts_ms,
        features: EpochFeatures {
            hr_bpm_60s: hr,
            z_hr: -1.5,
            hr_slope_4m: -0.2,
            r_var_120s: 0.4,
            ln_rmssd_60s: Some(3.9),
            delta_ln_rmssd_60s: Some(0.2),
            rmssd_sdnn_120s: Some(1.0),
        },
        baseline_mu_hr: 70.0,
        baseline_sigma_hr: 2.2,
        baseline_frozen: true,
        coverage: 1.0,
        hrv_valid,
        rr_artifact_frac: if hrv_valid { 0.01 } else { 0.25 },
        flatline_stale: false,
        accumulators_frozen: frozen,
        p_active_wake: 0.05,
        p_quiet_wake: 0.25,
        p_sleep: 0.70,
        state: bpmute::sleep_engine::DetectorState::Monitoring,
    };
    let mut onset_sess = make_clean_session(0, "w-1", 70.0, 58.0, 0.35);
    onset_sess.session.onset_confirmed_ts_ms = None;
    onset_sess.session.sleeping_ts_ms = None;
    onset_sess.session.sleep_mu_hr = None;
    onset_sess.session.post_trigger_sleep_sec = 0;
    let onset_ts = onset_sess.session.start_ts_ms + 600_000;
    onset_sess.feedback = Some(SessionFeedbackRecord {
        id: "fb-low-sqi".to_string(),
        session_id: onset_sess.session.id.clone(),
        verdict: None,
        manual_onset_ts_ms: Some(onset_ts),
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 2_000,
    });
    onset_sess.epochs = vec![
        make_ep(onset_ts + 60_000, 56.0, false, false),
        make_ep(onset_ts + 120_000, 58.0, false, false),
    ];

    let low_sqi_cal = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![onset_sess.clone()],
        ..Default::default()
    });
    assert_eq!(low_sqi_cal.valid_sessions, 1);
    assert!((low_sqi_cal.mu_sleep.unwrap() - 57.0).abs() < 1e-12);
    assert_eq!(low_sqi_cal.mu_ln_rmssd_sleep, None);
    assert!((low_sqi_cal.tau_p_sleep_offset - (-0.005)).abs() < 1e-12);

    onset_sess.epochs = vec![
        make_ep(onset_ts + 60_000, 56.0, true, false),
        make_ep(onset_ts + 120_000, 58.0, true, false),
    ];
    let frozen_cal = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![onset_sess.clone()],
        ..Default::default()
    });
    assert_eq!(frozen_cal.valid_sessions, 1);
    assert_eq!(frozen_cal.mu_sleep, None);
    assert!((frozen_cal.tau_p_sleep_offset - (-0.005)).abs() < 1e-12);

    // MissedSleep tau_p_sleep_offset worked example:
    // without --onset: ETA_MISSED_TAU (-0.010), dwell_adjust_sec (-15);
    // with --onset on unconfirmed session: ETA_MISSED_TAU (-0.010) + manual onset nudge (-0.005) = -0.015.
    let mut missed_no_onset = onset_sess.clone();
    missed_no_onset.feedback = Some(SessionFeedbackRecord {
        id: "fb-missed-no-onset".to_string(),
        session_id: missed_no_onset.session.id.clone(),
        verdict: Some(FeedbackVerdict::MissedSleep),
        manual_onset_ts_ms: None,
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 3_000,
    });
    let missed_only_cal = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![missed_no_onset],
        ..Default::default()
    });
    assert!((missed_only_cal.tau_p_sleep_offset - (-0.010)).abs() < 1e-12);
    assert_eq!(missed_only_cal.dwell_adjust_sec, -15);

    let mut missed_with_onset = onset_sess;
    missed_with_onset.feedback = Some(SessionFeedbackRecord {
        id: "fb-missed-with-onset".to_string(),
        session_id: missed_with_onset.session.id.clone(),
        verdict: Some(FeedbackVerdict::MissedSleep),
        manual_onset_ts_ms: Some(onset_ts),
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 4_000,
    });
    let missed_onset_cal = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions: vec![missed_with_onset],
        ..Default::default()
    });
    assert!((missed_onset_cal.tau_p_sleep_offset - (-0.015)).abs() < 1e-12);
    assert_eq!(missed_onset_cal.dwell_adjust_sec, -15);
}

#[test]
fn pre_candidate_baseline_prioritized_over_warmup_in_recomputation() {
    let wearables = vec![WearableSeedMeta {
        wearable_id: "w-1".to_string(),
        supports_rr: true,
        supports_contact: true,
    }];
    let mut sess = make_clean_session(0, "w-1", 80.0, 58.0, 0.28);
    // warmup_mu_hr is 80.0, but pre_candidate_mu_hr is 65.0
    sess.session.warmup_mu_hr = Some(80.0);
    sess.session.warmup_sigma_hr = Some(3.5);
    sess.session.pre_candidate_mu_hr = Some(65.0);
    sess.session.pre_candidate_sigma_hr = Some(2.2);
    sess.session.delta_hr_onset = None;

    let cal = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![sess],
        ..Default::default()
    });

    assert_eq!(cal.valid_sessions, 1);
    let mu_wake = cal.mu_wake.expect("mu_wake must be populated");
    assert!(
        (mu_wake - 65.0).abs() < (mu_wake - 80.0).abs(),
        "mu_wake ({mu_wake}) must anchor to pre_candidate_mu_hr (65.0) rather than warmup_mu_hr (80.0)"
    );

    let delta = cal
        .delta_hr_onset
        .expect("delta_hr_onset must be populated");
    assert!(
        (delta - (-7.0)).abs() < (delta - (-22.0)).abs(),
        "delta_hr_onset ({delta}) must anchor to 58.0 - 65.0 (-7.0) rather than 58.0 - 80.0 (-22.0)"
    );
}

#[test]
fn legacy_session_without_pre_candidate_falls_back_to_warmup_mu_hr() {
    let wearables = vec![WearableSeedMeta {
        wearable_id: "w-1".to_string(),
        supports_rr: true,
        supports_contact: true,
    }];
    let mut sess = make_clean_session(0, "w-1", 70.0, 58.0, 0.28);
    sess.session.warmup_mu_hr = Some(70.0);
    sess.session.pre_candidate_mu_hr = None;
    sess.session.delta_hr_onset = None;

    let cal_legacy = recompute_calibration(&LedgerRecomputeInput {
        wearables: wearables.clone(),
        sessions: vec![sess.clone()],
        ..Default::default()
    });

    assert_eq!(cal_legacy.valid_sessions, 1);
    let mu_wake = cal_legacy.mu_wake.expect("mu_wake must be populated");
    assert!((mu_wake - 70.0).abs() < 1e-12);

    // Identical session where pre_candidate_mu_hr explicitly equals 70.0
    let mut sess_with_pre = sess;
    sess_with_pre.session.pre_candidate_mu_hr = Some(70.0);
    let cal_with_pre = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions: vec![sess_with_pre],
        ..Default::default()
    });

    // Exact backward compatibility: fallback to warmup_mu_hr produces identical results
    assert_eq!(cal_legacy.mu_wake, cal_with_pre.mu_wake);
    assert_eq!(cal_legacy.delta_hr_onset, cal_with_pre.delta_hr_onset);
}

#[test]
fn manual_onset_evidence_prioritizes_pre_candidate_mu_hr_in_recomputation() {
    let wearables = vec![WearableSeedMeta {
        wearable_id: "w-1".to_string(),
        supports_rr: true,
        supports_contact: true,
    }];
    let mut sess = make_clean_session(0, "w-1", 80.0, 58.0, 0.28);
    sess.session.warmup_mu_hr = Some(80.0);
    sess.session.pre_candidate_mu_hr = Some(65.0);
    let onset_ts = sess.session.start_ts_ms + 600_000;
    sess.feedback = Some(SessionFeedbackRecord {
        id: "fb-manual-onset".to_string(),
        session_id: sess.session.id.clone(),
        verdict: None,
        manual_onset_ts_ms: Some(onset_ts),
        manual_avg_sleep_hr: None,
        notes: None,
        updated_at_ms: 1_000,
    });
    sess.epochs = vec![Epoch {
        session_index: 1,
        ts_ms: onset_ts + 60_000,
        features: bpmute::sleep_engine::EpochFeatures {
            hr_bpm_60s: 56.0,
            z_hr: -1.5,
            hr_slope_4m: -0.2,
            r_var_120s: 0.4,
            ln_rmssd_60s: Some(3.9),
            delta_ln_rmssd_60s: Some(0.2),
            rmssd_sdnn_120s: Some(1.0),
        },
        baseline_mu_hr: 70.0,
        baseline_sigma_hr: 2.2,
        baseline_frozen: true,
        coverage: 1.0,
        hrv_valid: true,
        rr_artifact_frac: 0.01,
        flatline_stale: false,
        accumulators_frozen: false,
        p_active_wake: 0.05,
        p_quiet_wake: 0.25,
        p_sleep: 0.70,
        state: bpmute::sleep_engine::DetectorState::Monitoring,
    }];

    let cal = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions: vec![sess],
        ..Default::default()
    });

    assert_eq!(cal.valid_sessions, 1);
    let delta = cal
        .delta_hr_onset
        .expect("delta_hr_onset must be populated");
    assert!(
        (delta - (-9.0)).abs() < (delta - (-20.0)).abs(),
        "delta_hr_onset ({delta}) must anchor to 56.0 - 65.0 (-9.0) rather than 56.0 - 80.0 (-24.0)"
    );
}

#[test]
fn calibration_v2_caps_hr_var_floor_at_0_40_and_preserves_low_noise_floors() {
    assert_eq!(CALIBRATION_ALGORITHM_VERSION, 2);
    assert_eq!(CalibrationState::default().algorithm_version, 2);

    let noisy_ppg = "wearable-noisy-ppg";
    let clean_strap = "wearable-clean-strap";
    let ultra_clean = "wearable-ultra-clean";
    let wearables = vec![
        WearableSeedMeta {
            wearable_id: noisy_ppg.to_string(),
            supports_rr: false,
            supports_contact: true,
        },
        WearableSeedMeta {
            wearable_id: clean_strap.to_string(),
            supports_rr: true,
            supports_contact: true,
        },
        WearableSeedMeta {
            wearable_id: ultra_clean.to_string(),
            supports_rr: true,
            supports_contact: true,
        },
    ];

    let mut sessions = Vec::new();
    for i in 0..10 {
        let ratio = if i % 2 == 0 { 0.65 } else { 0.75 };
        sessions.push(make_clean_session(i, noisy_ppg, 66.0, 58.0, ratio));
    }
    for i in 10..16 {
        sessions.push(make_clean_session(i, clean_strap, 66.0, 58.0, 0.12));
    }
    for i in 16..26 {
        sessions.push(make_clean_session(i, ultra_clean, 66.0, 58.0, 0.01));
    }

    let cal = recompute_calibration(&LedgerRecomputeInput {
        wearables,
        sessions,
        ..Default::default()
    });
    assert_eq!(cal.algorithm_version, 2);

    let noisy_floor = cal.wearables[noisy_ppg].hr_var_floor;
    assert!(
        (noisy_floor - 0.40).abs() < 1e-12,
        "noisy wrist PPG with 0.65-0.75 sleep_hr_var_ratio must cap at 0.40, got {noisy_floor}"
    );
    assert_eq!(cal.wearable_floor(noisy_ppg).clamped(), 0.40);

    let clean_floor = cal.wearables[clean_strap].hr_var_floor;
    assert!(
        (0.10..0.20).contains(&clean_floor),
        "low-noise wearable must retain individualized floor below 0.40, got {clean_floor}"
    );

    let ultra_floor = cal.wearables[ultra_clean].hr_var_floor;
    assert!(
        (0.05..0.15).contains(&ultra_floor),
        "ultra-low ratio must respect 0.05 minimum floor, got {ultra_floor}"
    );
}
