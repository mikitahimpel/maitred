use super::*;
use crate::system::Pressure;

const GB: u64 = 1024 * 1024 * 1024;

fn lock(capacity: u32) -> Lock {
    Lock {
        capacity,
        block_at: Pressure::Warn,
        min_free_memory_bytes: 2 * GB,
        max_cpu_percent: 85.0,
        memory_bytes: 6 * GB,
        cpu_cores: 4.0,
        warmup_seconds: 90,
        starts_at_once: None,
        priority: 0,
        idle_release_minutes: None,
        group: None,
        plugin: None,
        env: BTreeMap::new(),
        shims: Vec::new(),
        reconcile: false,
        hand_over: false,
    }
}

fn calm() -> Load {
    Load {
        pressure: Some(Pressure::Normal),
        available_bytes: Some(32 * GB),
        cpu_busy_percent: Some(20.0),
        cores: 10.0,
    }
}

fn holding(lock: &str, warming: bool) -> Holding<'_> {
    Holding {
        lock,
        group: None,
        memory_bytes: 6 * GB,
        cpu_cores: 4.0,
        warming,
    }
}

fn decide(holdings: &[Holding], waiters: &[Waiting], load: Load, lock: &Lock) -> Option<Refusal> {
    let groups = BTreeMap::new();
    let snapshot = Snapshot {
        holdings,
        waiters,
        groups: &groups,
        load,
    };
    refusal(&snapshot, 10, "build", lock)
}

#[test]
fn calm_mac_with_room_admits() {
    assert_eq!(decide(&[], &[], calm(), &lock(2)), None);
}

#[test]
fn capacity_is_a_hard_limit() {
    let holdings = [holding("build", false), holding("build", false)];
    let refusal = decide(&holdings, &[], calm(), &lock(2)).unwrap();
    assert!(matches!(refusal, Refusal::Capacity(_)));
}

#[test]
fn earlier_tickets_go_first() {
    let waiters = [Waiting {
        ticket: 3,
        lock: "build",
        priority: 0,
        blocked_by_load: false,
    }];
    let refusal = decide(&[], &waiters, calm(), &lock(2)).unwrap();
    assert!(matches!(refusal, Refusal::Queue(_)));
}

#[test]
fn high_pressure_refuses() {
    let load = Load {
        pressure: Some(Pressure::Warn),
        ..calm()
    };
    assert!(decide(&[], &[], load, &lock(2)).unwrap().is_load());
}

#[test]
fn work_still_warming_up_counts_against_memory() {
    // 12 GB free, 6 GB held for a build that just started, 6 more asked: 0 left < 2.
    let load = Load {
        available_bytes: Some(12 * GB),
        ..calm()
    };
    let holdings = [holding("build", true)];
    assert!(decide(&holdings, &[], load, &lock(3)).unwrap().is_load());
    let settled = [holding("build", false)];
    assert_eq!(decide(&settled, &[], load, &lock(3)), None);
}

#[test]
fn cores_count_against_the_cpu_limit() {
    // 10 cores, 10% busy, one warming build of 4 cores, 4 more asked: 90% > 85%.
    let load = Load {
        cpu_busy_percent: Some(10.0),
        ..calm()
    };
    let holdings = [holding("build", true)];
    assert!(decide(&holdings, &[], load, &lock(3)).unwrap().is_load());
    let settled = [holding("build", false)];
    assert_eq!(decide(&settled, &[], load, &lock(3)), None);
}

#[test]
fn a_busy_cpu_holds_back_a_second_job_but_not_the_first() {
    let load = Load {
        cpu_busy_percent: Some(95.0),
        ..calm()
    };
    assert_eq!(decide(&[], &[], load, &lock(3)), None);
    let settled = [holding("build", false)];
    assert!(decide(&settled, &[], load, &lock(3)).unwrap().is_load());
}

#[test]
fn only_so_many_instances_start_at_once() {
    let mut sim = lock(4);
    sim.starts_at_once = Some(1);
    let booting = [holding("build", true)];
    let refusal = decide(&booting, &[], calm_for_many(), &sim).unwrap();
    assert!(!refusal.is_load());
    let booted = [holding("build", false)];
    assert_eq!(decide(&booted, &[], calm_for_many(), &sim), None);
}

/// Enough memory and cores that only the rule under test can refuse.
fn calm_for_many() -> Load {
    Load {
        available_bytes: Some(64 * GB),
        cores: 64.0,
        ..calm()
    }
}

#[test]
fn a_lone_job_is_not_refused_for_its_own_estimate() {
    let load = Load {
        available_bytes: Some(5 * GB),
        cpu_busy_percent: Some(100.0),
        ..calm()
    };
    assert_eq!(decide(&[], &[], load, &lock(2)), None);
}

#[test]
fn higher_priority_waiting_on_load_goes_first() {
    let waiters = [Waiting {
        ticket: 4,
        lock: "sim",
        priority: 5,
        blocked_by_load: true,
    }];
    assert!(decide(&[], &waiters, calm(), &lock(2)).unwrap().is_load());
}

#[test]
fn groups_share_one_capacity() {
    let mut build = lock(5);
    build.group = Some("heavy".into());
    let mut groups = BTreeMap::new();
    groups.insert("heavy".to_string(), GroupTable { capacity: 1 });
    let sim = Holding {
        group: Some("heavy"),
        ..holding("sim", false)
    };
    let holdings = [sim];
    let snapshot = Snapshot {
        holdings: &holdings,
        waiters: &[],
        groups: &groups,
        load: calm(),
    };
    let refusal = refusal(&snapshot, 10, "build", &build).unwrap();
    assert!(matches!(refusal, Refusal::Capacity(_)));
}
