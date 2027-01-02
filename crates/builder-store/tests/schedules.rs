use builder_core::domain::schedule::{
    Access, Cadence, Definition, RunStatus, ScheduleRepository, ScheduleState,
};
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_store::Store;
use chrono::DateTime;
fn timestamp(value: &str) -> i64 {
    DateTime::parse_from_rfc3339(value).unwrap().timestamp()
}
fn definition(home: &std::path::Path) -> Definition {
    Definition {
        name: "Build monitor".into(),
        prompt: "Inspect recent failures".into(),
        workspace: dunce::canonicalize(home).unwrap(),
        profile: "local".into(),
        model: None,
        cadence: Cadence::Every { seconds: 60 },
        access: Access::ReadOnly,
        timeout_seconds: 60,
    }
}
#[test]
fn interval_is_exact_and_coalesces_sleep_without_drift() {
    let cadence = Cadence::Every { seconds: 90 * 60 };
    assert_eq!(cadence.first(100).unwrap(), 5500);
    assert_eq!(
        cadence.next_after(5500, 5500 + 3 * 5400 + 20).unwrap(),
        Some(5500 + 4 * 5400)
    );
    assert!(Cadence::Every { seconds: 59 }.validate().is_err());
    for bad in ["", "💥", "0m", "-1h", "18446744073709551615d"] {
        assert!(builder_core::domain::schedule::duration(bad).is_err());
    }
}
#[test]
fn calendar_respects_timezone_and_daylight_saving() {
    let cadence = Cadence::Cron {
        expression: "0 9 * * MON-FRI".into(),
        timezone: "America/Chicago".into(),
    };
    let friday = timestamp("2026-03-06T09:00:00-06:00");
    assert_eq!(
        cadence.first(friday).unwrap(),
        timestamp("2026-03-09T09:00:00-05:00")
    );
    let missing = Cadence::Cron {
        expression: "30 2 * * *".into(),
        timezone: "America/Chicago".into(),
    };
    assert_eq!(
        missing
            .first(timestamp("2026-03-08T00:00:00-06:00"))
            .unwrap(),
        timestamp("2026-03-08T03:00:00-05:00")
    );
    assert!(
        Cadence::Cron {
            expression: "0 9 * * *".into(),
            timezone: "not/a-zone".into()
        }
        .validate()
        .is_err()
    );
    assert!(
        Cadence::Cron {
            expression: "0 0 9 * * *".into(),
            timezone: "UTC".into()
        }
        .validate()
        .is_err()
    );
}
#[test]
fn persisted_occurrences_are_claimed_once_and_slow_runs_skip_backlog() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), 1000)
        .unwrap();
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let owner = store.scheduler_lock().unwrap();
    assert!(store.schedule_claim(&owner, 1059).unwrap().is_none());
    let (_, run) = store.schedule_claim(&owner, 2000).unwrap().unwrap();
    assert_eq!(run.occurrence, 1060);
    assert!(store.schedule_claim(&owner, 3000).unwrap().is_none());
    assert!(store.schedule_enqueue(&schedule.id, 3000).is_err());
    store
        .schedule_finish(&run.id, RunStatus::Succeeded, "ok", 3000)
        .unwrap();
    assert_eq!(store.schedule_get(&schedule.id).unwrap().next_due, 3040);
    assert!(store.schedule_claim(&owner, 3000).unwrap().is_none());
    assert_eq!(store.schedule_runs(&schedule.id, 20).unwrap().len(), 1);
}
#[test]
fn runner_ownership_is_exclusive_and_released_with_process_guard() {
    let home = tempfile::tempdir().unwrap();
    let a = Store::open(home.path()).unwrap();
    let b = Store::open(home.path()).unwrap();
    assert!(!a.scheduler_running().unwrap());
    let owner = a.scheduler_lock().unwrap();
    assert!(b.scheduler_running().unwrap());
    assert!(b.scheduler_lock().is_err());
    drop(owner);
    assert!(!b.scheduler_running().unwrap());
    assert!(b.scheduler_lock().is_ok());
}
#[test]
fn abandoned_runs_pause_and_never_replay_after_restart() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), 1000)
        .unwrap();
    let owner = store.scheduler_lock().unwrap();
    let (_, run) = store.schedule_claim(&owner, 1060).unwrap().unwrap();
    let session = store
        .create("test", "local", home.path(), "system")
        .unwrap();
    store.schedule_attach_session(&run.id, &session).unwrap();
    drop(owner);
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let owner = store.scheduler_lock().unwrap();
    assert_eq!(store.schedule_recover(&owner, 2000).unwrap(), 1);
    assert_eq!(store.schedule_recover(&owner, 2001).unwrap(), 0);
    assert!(store.schedule_claim(&owner, 3000).unwrap().is_none());
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Paused
    ));
    let runs = store.schedule_runs(&schedule.id, 20).unwrap();
    assert_eq!(runs[0].status, RunStatus::Interrupted);
    assert_eq!(runs[0].session_id.as_deref(), Some(session.as_str()));
    store.schedule_resume(&schedule.id, 3000).unwrap();
    assert_eq!(store.schedule_get(&schedule.id).unwrap().next_due, 3060);
}
#[test]
fn pause_cancels_queue_delete_preserves_history_and_running_work_is_honest() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), 1000)
        .unwrap();
    store.schedule_enqueue(&schedule.id, 1001).unwrap();
    store.schedule_pause(&schedule.id, false, 1002).unwrap();
    assert_eq!(
        store.schedule_runs(&schedule.id, 20).unwrap()[0].status,
        RunStatus::Cancelled
    );
    store.schedule_enqueue(&schedule.id, 1003).unwrap();
    let owner = store.scheduler_lock().unwrap();
    let (_, run) = store.schedule_claim(&owner, 1003).unwrap().unwrap();
    store.schedule_pause(&schedule.id, true, 1004).unwrap();
    assert!(store.schedule_resume(&schedule.id, 1005).is_err());
    assert!(store.schedule_enqueue(&schedule.id, 1005).is_err());
    assert_eq!(
        store.schedule_runs(&schedule.id, 20).unwrap()[0].status,
        RunStatus::Running
    );
    store
        .schedule_finish(&run.id, RunStatus::Failed, "test", 1006)
        .unwrap();
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Deleted
    ));
    assert!(store.schedules().unwrap().is_empty());
    assert_eq!(store.schedule_runs(&schedule.id, 20).unwrap().len(), 2);
}
#[test]
fn overdue_one_shot_fires_once_and_failure_requires_explicit_action() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let mut def = definition(home.path());
    def.cadence = Cadence::At { timestamp: 1100 };
    let schedule = store.schedule_create(&def, 1000).unwrap();
    let owner = store.scheduler_lock().unwrap();
    let (_, run) = store.schedule_claim(&owner, 5000).unwrap().unwrap();
    store
        .schedule_finish(&run.id, RunStatus::Succeeded, "ok", 5001)
        .unwrap();
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Completed
    ));
    assert!(store.schedule_claim(&owner, 6000).unwrap().is_none());
    store.schedule_enqueue(&schedule.id, 6000).unwrap();
    let (_, run) = store.schedule_claim(&owner, 6000).unwrap().unwrap();
    store
        .schedule_finish(&run.id, RunStatus::Blocked, "permission", 6001)
        .unwrap();
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Paused
    ));
}
#[test]
fn schema_thirteen_upgrade_preserves_conversations() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let id = store
        .create("keep me", "local", home.path(), "original instructions")
        .unwrap();
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE schedule_runs; DROP TABLE schedules; PRAGMA user_version=13;")
        .unwrap();
    drop(db);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(store.session(&id).unwrap().title, "keep me");
    assert_eq!(
        store.messages(&id).unwrap()[0].content.as_deref(),
        Some("original instructions")
    );
    assert!(
        store
            .schedule_create(&definition(home.path()), 1000)
            .is_ok()
    );
}

#[test]
fn schema_fourteen_upgrade_preserves_runs_and_supports_unverified() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let schedule = store
        .schedule_create(&definition(home.path()), 1000)
        .unwrap();
    let owner = store.scheduler_lock().unwrap();
    let (_, run) = store.schedule_claim(&owner, 1060).unwrap().unwrap();
    store
        .schedule_finish(&run.id, RunStatus::Succeeded, "preserved", 1061)
        .unwrap();
    drop(owner);
    drop(store);
    let db = rusqlite::Connection::open(home.path().join("buildog.sqlite3")).unwrap();
    db.execute_batch("PRAGMA user_version=14;").unwrap();
    drop(db);
    let mut store = Store::open(home.path()).unwrap();
    assert_eq!(
        store.schedule_run(&run.id).unwrap().detail.as_deref(),
        Some("preserved")
    );
    let owner = store.scheduler_lock().unwrap();
    let (_, next) = store.schedule_claim(&owner, 1120).unwrap().unwrap();
    store
        .schedule_finish(&next.id, RunStatus::Unverified, "response only", 1121)
        .unwrap();
    assert_eq!(
        store.schedule_run(&next.id).unwrap().status,
        RunStatus::Unverified
    );
    assert!(matches!(
        store.schedule_get(&schedule.id).unwrap().state,
        ScheduleState::Active
    ));
    assert!(store.schedule_claim(&owner, 1121).unwrap().is_none());
}

#[test]
fn calendar_uses_conventional_weekday_numbers_and_day_or_semantics() {
    let weekdays = Cadence::Cron {
        expression: "0 9 * * 1-5".into(),
        timezone: "UTC".into(),
    };
    assert_eq!(
        weekdays.first(timestamp("2026-09-18T09:00:00Z")).unwrap(),
        timestamp("2026-09-21T09:00:00Z")
    );
    for sunday in ["0", "7", "SUN"] {
        let cadence = Cadence::Cron {
            expression: format!("0 9 * * {sunday}"),
            timezone: "UTC".into(),
        };
        assert_eq!(
            cadence.first(timestamp("2026-09-18T09:00:00Z")).unwrap(),
            timestamp("2026-09-20T09:00:00Z")
        );
    }
    // Conventional cron matches either the restricted month-day or weekday.
    let either = Cadence::Cron {
        expression: "0 9 1 * MON".into(),
        timezone: "UTC".into(),
    };
    assert_eq!(
        either.first(timestamp("2026-09-18T09:00:00Z")).unwrap(),
        timestamp("2026-09-21T09:00:00Z")
    );
}

#[test]
fn fixed_calendar_time_runs_once_during_the_fall_overlap() {
    let cadence = Cadence::Cron {
        expression: "30 1 * * *".into(),
        timezone: "America/Chicago".into(),
    };
    let first = cadence
        .first(timestamp("2026-11-01T00:00:00-05:00"))
        .unwrap();
    assert_eq!(first, timestamp("2026-11-01T01:30:00-05:00"));
    assert_eq!(
        cadence.next_after(first, first).unwrap(),
        Some(timestamp("2026-11-02T01:30:00-06:00"))
    );
}

#[test]
fn a_repeated_request_id_returns_the_first_schedule_and_creates_one_row() {
    use builder_store::RequestedSchedule;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let request = uuid::Uuid::new_v4().to_string();
    let RequestedSchedule::Created(first) = store
        .schedule_create_once(&definition(home.path()), 1000, &request, 50, 1000)
        .unwrap()
    else {
        panic!("the first request creates");
    };
    // Even a different definition, a later clock and a restart answer with the first.
    drop(store);
    let mut store = Store::open(home.path()).unwrap();
    let mut other = definition(home.path());
    other.prompt = "something else".into();
    let RequestedSchedule::Existing(again) = store
        .schedule_create_once(&other, 9000, &request, 50, 1000)
        .unwrap()
    else {
        panic!("a repeat returns the schedule it made");
    };
    assert_eq!(again.id, first.id);
    assert_eq!(again.definition.prompt, "Inspect recent failures");
    assert_eq!(store.schedules().unwrap().len(), 1);
    // The memory of the request outlives the schedule's deletion.
    store.schedule_pause(&first.id, true, 2000).unwrap();
    assert!(matches!(
        store
            .schedule_create_once(&definition(home.path()), 3000, &request, 50, 1000)
            .unwrap(),
        RequestedSchedule::Existing(_)
    ));
    assert!(store.schedules().unwrap().is_empty());
}

#[test]
fn a_workspace_holds_at_most_the_requested_number_of_schedules() {
    use builder_store::RequestedSchedule;
    let home = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let mut ids = vec![];
    for _ in 0..3 {
        let RequestedSchedule::Created(schedule) = store
            .schedule_create_once(
                &definition(home.path()),
                1000,
                &uuid::Uuid::new_v4().to_string(),
                3,
                1000,
            )
            .unwrap()
        else {
            panic!("under the cap");
        };
        ids.push(schedule.id);
    }
    let over = uuid::Uuid::new_v4().to_string();
    assert!(matches!(
        store
            .schedule_create_once(&definition(home.path()), 1000, &over, 3, 1000)
            .unwrap(),
        RequestedSchedule::AtLimit(3)
    ));
    // Another workspace has its own allowance, and a deleted schedule frees one.
    assert!(matches!(
        store
            .schedule_create_once(&definition(elsewhere.path()), 1000, &over, 3, 1000)
            .unwrap(),
        RequestedSchedule::Created(_)
    ));
    store.schedule_pause(&ids[0], true, 2000).unwrap();
    let again = uuid::Uuid::new_v4().to_string();
    assert!(matches!(
        store
            .schedule_create_once(&definition(home.path()), 1000, &again, 3, 1000)
            .unwrap(),
        RequestedSchedule::Created(_)
    ));
}

#[test]
fn schedules_are_capped_across_every_folder_too() {
    use builder_store::RequestedSchedule;
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let folders: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    for folder in &folders[..2] {
        let id = uuid::Uuid::new_v4().to_string();
        assert!(matches!(
            store
                .schedule_create_once(&definition(folder.path()), 1000, &id, 50, 2)
                .unwrap(),
            RequestedSchedule::Created(_)
        ));
    }
    // Each folder is far under its own cap, but the store is full.
    let id = uuid::Uuid::new_v4().to_string();
    assert!(matches!(
        store
            .schedule_create_once(&definition(folders[2].path()), 1000, &id, 50, 2)
            .unwrap(),
        RequestedSchedule::AtTotalLimit(2)
    ));
}

#[test]
fn schedule_update_and_manual_run_preserve_backward_compatible_definitions() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let created = store
        .schedule_create(&definition(home.path()), 1000)
        .unwrap();
    assert_eq!(created.next_due, 1060);
    assert_eq!(created.definition.model, None);

    let mut edited = created.definition.clone();
    edited.name = "Updated monitor".into();
    edited.model = Some("Qwen/Qwen3-32B".into());
    edited.cadence = Cadence::Every { seconds: 300 };
    let updated = store.schedule_update(&created.id, &edited, 1000).unwrap();
    assert_eq!(updated.definition.name, "Updated monitor");
    assert_eq!(updated.definition.model.as_deref(), Some("Qwen/Qwen3-32B"));
    assert_eq!(updated.next_due, 1300);

    store.schedule_pause(&created.id, false, 1010).unwrap();
    store.schedule_enqueue(&created.id, 1050).unwrap();

    let owner = store.scheduler_lock().unwrap();
    let (claimed, run) = store.schedule_claim(&owner, 1050).unwrap().unwrap();
    assert_eq!(claimed.id, created.id);
    assert_eq!(claimed.definition.model.as_deref(), Some("Qwen/Qwen3-32B"));
    assert!(run.manual);
    store
        .schedule_finish(&run.id, RunStatus::Succeeded, "ok", 1051)
        .unwrap();
    // Running it by hand neither resumes a paused schedule nor moves its time.
    let after = store.schedule_get(&created.id).unwrap();
    assert!(matches!(after.state, ScheduleState::Paused));
    assert_eq!(after.next_due, 1300);
}

#[test]
fn schedule_update_allows_metadata_edits_on_past_at_schedules_without_reactivating() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let mut def = definition(home.path());
    def.cadence = Cadence::At { timestamp: 2000 };

    // 1. Completed past one-shot `At` schedule: metadata edit succeeds & stays completed.
    let completed = store.schedule_create(&def, 1000).unwrap();
    let owner = store.scheduler_lock().unwrap();
    let (_, run) = store.schedule_claim(&owner, 2000).unwrap().unwrap();
    store
        .schedule_finish(&run.id, RunStatus::Succeeded, "done", 2005)
        .unwrap();
    assert!(matches!(
        store.schedule_get(&completed.id).unwrap().state,
        ScheduleState::Completed
    ));

    let mut meta_edit = completed.definition.clone();
    meta_edit.name = "Renamed completed one-shot".into();
    meta_edit.prompt = "Updated prompt".into();
    let updated = store
        .schedule_update(&completed.id, &meta_edit, 3000)
        .unwrap();
    assert_eq!(updated.definition.name, "Renamed completed one-shot");
    assert_eq!(updated.definition.prompt, "Updated prompt");
    assert!(matches!(updated.state, ScheduleState::Completed));
    assert_eq!(updated.next_due, 2000);

    // Changing to a different past `At` timestamp is still rejected.
    let mut new_past = meta_edit.clone();
    new_past.cadence = Cadence::At { timestamp: 2500 };
    assert!(
        store
            .schedule_update(&completed.id, &new_past, 3000)
            .is_err()
    );

    // Re-activating an expired `At` schedule via resume is still rejected.
    assert!(store.schedule_resume(&completed.id, 3000).is_err());

    // Rescheduling to a future `At` timestamp re-activates the completed schedule.
    let mut future = meta_edit.clone();
    future.cadence = Cadence::At { timestamp: 5000 };
    let reactivated = store.schedule_update(&completed.id, &future, 3000).unwrap();
    assert!(matches!(reactivated.state, ScheduleState::Active));
    assert_eq!(reactivated.next_due, 5000);

    // 2. Paused past one-shot `At` schedule: metadata edit succeeds & stays paused.
    let paused = store.schedule_create(&def, 1000).unwrap();
    store.schedule_pause(&paused.id, false, 1500).unwrap();
    let mut paused_edit = paused.definition.clone();
    paused_edit.name = "Renamed paused one-shot".into();
    let updated_paused = store
        .schedule_update(&paused.id, &paused_edit, 3000)
        .unwrap();
    assert_eq!(updated_paused.definition.name, "Renamed paused one-shot");
    assert!(matches!(updated_paused.state, ScheduleState::Paused));
    assert_eq!(updated_paused.next_due, 2000);
}
