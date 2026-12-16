//! One private output, one representative service and one inconclusive scan.
use super::{HashSet, Owner};

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
enum Phase {
    Preflight,
    Intent,
    Accepted,
    Verified,
    Closing,
    Delete,
    Reported,
    Complete,
    Incomplete,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
struct Build {
    phase: Phase,
    cancelled: bool,
    accepted: bool,
    pinned: bool,
    service: bool,
    transient: bool,
    owner: Owner,
}

fn explore(s: Build, seen: &mut HashSet<Build>, active: &mut HashSet<Build>) -> usize {
    use Phase::*;
    assert!(!active.contains(&s), "cycle {s:?}");
    if !seen.insert(s) {
        return 0;
    }
    active.insert(s);
    assert!(!s.service || (s.accepted && s.pinned));
    let mut edges = 0;
    let mut step = |next: Build| {
        if !s.accepted && next.accepted {
            assert_eq!(s.phase, Intent);
        }
        if next.phase == Delete {
            assert!(s.accepted && next.pinned && !s.service && s.owner == Owner::Mine);
        }
        if !s.service && next.service {
            assert!(s.phase == Verified && !s.cancelled);
        }
        if next.phase == Complete && next.accepted {
            assert_eq!(s.phase, Reported);
            assert!(!next.service && next.owner == Owner::Missing);
        }
        edges += 1 + explore(next, seen, active);
    };
    if !s.cancelled && matches!(s.phase, Preflight | Intent | Accepted | Verified) {
        step(Build {
            cancelled: true,
            ..s
        });
    }
    let phase = |phase| Build { phase, ..s };
    match s.phase {
        Preflight => {
            step(phase(Complete)); // collision or no command
            if !s.cancelled {
                step(phase(Intent));
            }
        }
        Intent => step(Build {
            accepted: true,
            ..phase(Accepted)
        }),
        Accepted => {
            step(Build {
                pinned: true,
                owner: Owner::Mine,
                ..phase(Verified)
            });
            for owner in [Owner::Mine, Owner::Missing, Owner::Foreign, Owner::InUse] {
                step(Build {
                    owner,
                    ..phase(Closing)
                });
            }
        }
        Verified => {
            if !s.cancelled && !s.service {
                step(Build { service: true, ..s });
            }
            for owner in [Owner::Mine, Owner::Missing, Owner::Foreign, Owner::InUse] {
                step(Build {
                    owner,
                    ..phase(Closing)
                });
            }
        }
        Closing => {
            step(phase(Incomplete)); // deadline, even when nothing is visible
            if s.service {
                step(Build {
                    service: false,
                    ..s
                });
            } else {
                if !s.transient {
                    step(Build {
                        transient: true,
                        ..s
                    });
                }
                if !s.pinned && s.owner == Owner::Missing {
                    step(Build {
                        owner: Owner::Mine,
                        ..s
                    });
                }
                if s.owner == Owner::Mine {
                    step(Build {
                        pinned: true,
                        ..phase(Delete)
                    });
                }
            }
        }
        Delete => {
            step(phase(Incomplete)); // refusal, malformed or lost batch report
            step(Build {
                owner: Owner::Missing,
                ..phase(Reported)
            });
        }
        Reported => {
            step(phase(Incomplete));
            step(phase(Complete));
        }
        Complete | Incomplete => (),
    }
    assert_eq!(edges == 0, matches!(s.phase, Complete | Incomplete));
    active.remove(&s);
    edges
}

pub(super) fn check() {
    let mut seen = HashSet::new();
    let edges = explore(
        Build {
            phase: Phase::Preflight,
            cancelled: false,
            accepted: false,
            pinned: false,
            service: false,
            transient: false,
            owner: Owner::Missing,
        },
        &mut seen,
        &mut HashSet::new(),
    );
    assert!(seen
        .iter()
        .any(|s| s.phase == Phase::Complete && s.cancelled && s.accepted && s.transient));
    assert!(seen.iter().any(|s| s.phase == Phase::Incomplete
        && s.accepted
        && !s.pinned
        && s.owner == Owner::Missing));
    println!("build: {} states, {edges} edges", seen.len());
}
