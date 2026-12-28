use super::*;
use crate::system::Pressure;

const GB: u64 = 1024 * 1024 * 1024;

fn lock(capacity: u32) -> Lock {
    Lock {
        capacity,
        block_at: Pressure::Warn,
        min_free_memory_bytes: 2 * GB,
        max_load_per_core: 1.5,
        memory_bytes: 6 * GB,
        cpu_cores: 4.0,
        warmup_seconds: 90,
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
        load_average: Some(2.0),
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
fn cores_count_against_the_load_limit() {
    // 10 cores, load 8, one warming build of 4 cores, 4 more asked: 1.6 per core > 1.5.
    let load = Load {
        load_average: Some(8.0),
        ..calm()
    };
    let holdings = [holding("build", true)];
    assert!(decide(&holdings, &[], load, &lock(3)).unwrap().is_load());
}

#[test]
fn a_lone_job_is_not_refused_for_its_own_estimate() {
    let load = Load {
        available_bytes: Some(5 * GB),
        load_average: Some(12.0),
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
