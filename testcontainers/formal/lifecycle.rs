//! Bounded depth-first exploration. See README.md for the abstraction relation.
use std::collections::HashSet;

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
enum Owner {
    Missing,
    Mine,
    Foreign,
    InUse,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
enum Phase {
    Boot,
    Idle,
    Posting,
    Registered,
    Discover,
    Inspect,
    Delete,
    Done,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
struct State {
    phase: Phase,
    eof: bool,
    cancelled: bool,
    next: usize,
    objects: [Owner; 3], // container, network, volume; cleanup in index order
    ledger: u8,
    uncertain: u8,
    late: u8,
    cursor: usize,
    round: u8,
    deleted: u8,
}

fn bit(i: usize) -> u8 {
    1 << i
}

impl State {
    fn successors(self) -> Vec<Self> {
        use Owner::*;
        use Phase::*;
        let mut out = Vec::new();
        let mut push = |phase| out.push(Self { phase, ..self });
        let i = self.cursor;
        let k = match self.next {
            3 => 1,
            2 => 2,
            _ => 0,
        }; // network, volume, container
        let mut advance = Self {
            phase: Inspect,
            cursor: i + 1,
            ..self
        };
        match self.phase {
            Boot => push(Idle),
            Idle if self.eof => push(Discover),
            Idle if self.next > 0 => out.push(Self {
                phase: Posting,
                uncertain: self.uncertain | bit(k),
                cancelled: false,
                ..self
            }),
            Idle => (),
            Posting => {
                for owner in [Mine, Missing, Foreign, InUse] {
                    if owner == InUse && k == 0 {
                        continue;
                    }
                    let mut post = Self {
                        phase: Registered,
                        next: self.next - 1,
                        ..self
                    };
                    post.objects[k] = owner;
                    out.push(post); // lost reply; list may even return a foreign candidate
                    if owner == Mine {
                        let mut delayed = post;
                        delayed.objects[k] = Missing;
                        delayed.late |= bit(k);
                        out.push(delayed);
                    }
                    post.uncertain &= !bit(k);
                    if owner != Missing {
                        post.ledger |= bit(k);
                    }
                    out.push(post);
                }
            }
            Registered => push(Idle), // reply delivered, cancelled or broken pipe
            Discover => {
                let mut scan = Self {
                    phase: Inspect,
                    cursor: 0,
                    ..self
                };
                if self.round == 0 {
                    out.push(scan);
                } // list unavailable
                scan.ledger |= self.uncertain;
                out.push(scan);
            }
            Inspect if i == 3 => {
                if self.round == 2 {
                    push(Done);
                } else {
                    let mut retry = Self {
                        phase: Discover,
                        round: self.round + 1,
                        ..self
                    };
                    for (j, object) in retry.objects.iter_mut().enumerate() {
                        if self.late & bit(j) != 0 {
                            *object = Mine;
                        }
                    }
                    retry.late = 0;
                    out.push(retry);
                }
            }
            Inspect => {
                if self.ledger & bit(i) == 0 {
                    out.push(advance);
                } else {
                    if self.round == 0 {
                        out.push(advance);
                    } // GET failed
                    match self.objects[i] {
                        Mine | InUse => out.push(Self {
                            phase: Delete,
                            ..self
                        }),
                        Missing | Foreign => {
                            advance.ledger &= !bit(i);
                            out.push(advance);
                        }
                    }
                }
            }
            Delete => {
                assert!(self.eof && self.ledger & bit(i) != 0);
                assert!(matches!(self.objects[i], Mine | InUse));
                if self.round == 0 {
                    out.push(advance);
                } // DELETE failed
                if self.objects[i] == InUse || (i != 0 && self.objects[0] == Mine) {
                    // Non-forcing daemon refusal. An external holder may detach.
                    out.push(advance);
                    if self.objects[i] == InUse && self.round < 2 {
                        advance.objects[i] = Mine;
                        out.push(advance);
                    }
                } else {
                    assert_eq!(self.deleted & bit(i), 0);
                    advance.deleted |= bit(i);
                    advance.objects[i] = Missing;
                    advance.ledger &= !bit(i);
                    out.push(advance);
                }
            }
            Done => {
                assert!(self.eof);
                assert!(!self.objects.contains(&Mine));
                assert_eq!(self.late, 0);
            }
        }
        if !self.eof {
            out.push(Self { eof: true, ..self });
        }
        if matches!(self.phase, Posting | Registered) && !self.cancelled {
            out.push(Self {
                cancelled: true,
                ..self
            });
        }
        // Replacement before readback must revoke authorization, even on retry.
        if self.phase == Inspect && i < 3 && self.objects[i] == Mine {
            let mut replaced = self;
            replaced.objects[i] = Foreign;
            out.push(replaced);
        }
        for next in &out {
            if self.eof {
                assert!(next.eof);
            }
            if next.phase == Posting && self.phase != Posting {
                assert!(self.phase == Idle && !self.eof && next.uncertain & bit(k) != 0);
            }
            if matches!(next.phase, Discover | Inspect | Delete | Done) {
                assert!(next.eof);
            }
            for j in 0..3 {
                if self.objects[j] == Foreign {
                    assert_eq!(next.objects[j], Foreign);
                }
                if next.objects[j] == Mine {
                    assert_ne!((next.ledger | next.uncertain) & bit(j), 0);
                }
            }
        }
        assert_eq!(out.is_empty(), self.phase == Done);
        out
    }
}

fn visit(state: State, seen: &mut HashSet<State>, active: &mut HashSet<State>) -> usize {
    assert!(!active.contains(&state), "nonterminating cycle: {state:?}");
    if !seen.insert(state) {
        return 0;
    }
    active.insert(state);
    let next = state.successors();
    let mut count = next.len();
    for child in next {
        count += visit(child, seen, active);
    }
    active.remove(&state);
    count
}

// A second projection explores two independent helpers competing for a
// single kind. Both draw the same three successive symbolic ULIDs, forcing
// collisions even though the production entropy makes them unlikely.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
enum Step {
    Fresh,
    Reserved,
    Committed,
    Conflict,
    Attached,
    Unresolved,
    Sweep,
    Done,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
struct Allocation {
    phase: [Step; 2],
    name: [usize; 2],
    cancelled: [bool; 2],
    // None = absent; 0 and 1 are distinct helper session labels, 2 is external.
    runtime: [Option<usize>; 3],
    retry: [bool; 2],
}

fn allocate(s: Allocation, seen: &mut HashSet<Allocation>, edges: &mut usize) {
    use Step::*;
    if !seen.insert(s) {
        return;
    }
    let mut progress = false;
    for job in 0..2 {
        let i = s.name[job];
        let peer = 1 - job;
        let mut successors = Vec::new();
        let mut go = |step| {
            let mut n = s;
            n.phase[job] = step;
            successors.push(n);
        };
        match s.phase[job] {
            Fresh => go(Reserved),
            Reserved => {
                go(Unresolved); // POST lost before commit or ambiguous error
                if s.runtime[i].is_none() {
                    let mut n = s;
                    n.runtime[i] = Some(job);
                    n.phase[job] = Committed;
                    successors.push(n);
                } else {
                    go(Conflict);
                }
            }
            Conflict => {
                go(Unresolved); // inspect failed, mismatched key or unrelated status
                if s.runtime[i].is_some_and(|owner| owner != job) {
                    let mut n = s;
                    if !s.cancelled[job] && i + 1 < s.runtime.len() {
                        n.name[job] += 1;
                        n.phase[job] = Reserved;
                    } else {
                        n.phase[job] = Done;
                    }
                    successors.push(n);
                }
            }
            Committed => {
                go(Unresolved); // lost reply, failed readback or identity mismatch
                if !s.cancelled[job] && s.runtime[i] == Some(job) {
                    go(Attached);
                }
            }
            Attached | Unresolved => go(Sweep), // EOF
            Sweep => {
                if !s.retry[job] {
                    let mut n = s;
                    n.retry[job] = true; // transient GET or DELETE
                    successors.push(n);
                }
                let mut n = s;
                if s.runtime[i] == Some(job) {
                    n.runtime[i] = None;
                }
                n.phase[job] = Done;
                successors.push(n);
            }
            Done => continue,
        }
        if matches!(s.phase[job], Reserved | Conflict | Committed) && !s.cancelled[job] {
            let mut n = s;
            n.cancelled[job] = true;
            successors.push(n);
        }
        for n in successors {
            progress = true;
            *edges += 1;
            if s.name[job] != n.name[job] {
                assert_eq!(s.phase[job], Conflict);
                assert!(s.runtime[i].is_some_and(|owner| owner != job));
                assert!(!s.cancelled[job] && n.name[job] == i + 1);
            }
            if n.phase[job] == Attached {
                assert!(!n.cancelled[job] && n.runtime[i] == Some(job));
                assert!(n.phase[peer] != Attached || n.name[peer] != i);
            }
            for k in 0..3 {
                if s.runtime[k] != n.runtime[k] {
                    assert_eq!(i, k);
                    if n.runtime[k].is_none() {
                        assert_eq!(s.phase[job], Sweep);
                        assert_eq!(s.runtime[k], Some(job));
                    } else {
                        assert_eq!(s.phase[job], Reserved);
                        assert!(s.runtime[k].is_none());
                    }
                }
            }
            if n.phase[job] == Done {
                assert!(!n.runtime.contains(&Some(job)));
            }
            allocate(n, seen, edges);
        }
    }
    assert_eq!(!progress, s.phase == [Done; 2]);
}

// Both projects have the same diagnostic name. Only the authenticated session
// selects slots in the shared runtime: network, volume, web and peer.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug, Default)]
struct Project {
    submitted: bool,
    ledger: u8,
    waits: u8,
    visible: bool,
    closing: bool,
    explicit: bool,
    transient: bool,
    unconfirmed: u8,
    ambiguous: u8,
    empty_scan: bool,
    rejected: Option<Owner>,
    done: bool,
    success: bool,
}

#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug, Default)]
struct Projects {
    jobs: [Project; 2],
    runtime: u8,
}

fn projects(state: Projects, seen: &mut HashSet<Projects>) -> usize {
    if !seen.insert(state) {
        return 0;
    }
    let mut edges = 0;
    for i in 0..2 {
        let job = state.jobs[i];
        let shift = i * 4;
        let own = 15 << shift;
        let present = (state.runtime & own) >> shift;
        assert_eq!(present & !(job.ledger | job.ambiguous), 0);
        assert_eq!(job.ambiguous & job.ledger, 0);
        if job.ambiguous != 0 {
            assert!(job.closing && !job.submitted && !job.success);
            assert!(matches!(job.ambiguous, 4 | 8));
            assert_eq!(present & 3, 3, "dependency lost before reconciliation");
        }
        assert!(!job.visible || (present == 15 && job.waits == 2 && !job.closing));
        assert!(
            !job.success
                || (job.explicit
                    && job.done
                    && job.ledger == 0
                    && job.unconfirmed == 0
                    && job.ambiguous == 0)
        );
        if job.done {
            continue;
        }
        let mut step = |next: Project, runtime: u8| {
            assert_eq!(state.runtime & !own, runtime & !own, "sibling changed");
            assert!(!job.closing || next.closing && (!next.submitted || job.submitted));
            let removed = state.runtime & !runtime;
            if removed & (3 << shift) != 0 {
                assert_eq!((job.ledger | job.ambiguous) & 12, 0);
                assert_eq!(job.unconfirmed, 0);
            }
            if job.ambiguous != 0 && next.ambiguous == 0 {
                assert_eq!(present & job.ambiguous, job.ambiguous);
                assert_eq!(next.ledger, job.ledger | job.ambiguous);
            }
            let mut successor = state;
            successor.jobs[i] = next;
            successor.runtime = runtime;
            assert_ne!(state, successor);
            edges += 1 + projects(successor, seen);
        };
        if !job.closing {
            // Cancellation, failed start/wait, Drop, or explicit down after publication.
            let closing = Project {
                closing: true,
                visible: false,
                ..job
            };
            step(closing, state.runtime);
            // An explicit down may also await the receipt left by failed or
            // cancelled startup. Observing the receipt cannot affect the sweep.
            step(
                Project {
                    explicit: true,
                    ..closing
                },
                state.runtime,
            );
        }
        if job.submitted {
            // Accepted work can commit even after the caller cancelled.
            let key = bit(job.ledger.count_ones() as usize);
            if key & 12 != 0 {
                // A lost reply terminates submission, not the daemon operation.
                step(
                    Project {
                        submitted: false,
                        closing: true,
                        ambiguous: key,
                        ..job
                    },
                    state.runtime,
                );
            }
            step(
                Project {
                    submitted: false,
                    ledger: job.ledger | key,
                    ..job
                },
                state.runtime | (key << shift),
            );
        } else if job.closing {
            if job.ledger == 0 {
                step(
                    Project {
                        done: true,
                        success: job.explicit,
                        ..job
                    },
                    state.runtime,
                );
            } else {
                if !job.transient {
                    step(
                        Project {
                            transient: true,
                            ..job
                        },
                        state.runtime,
                    );
                }
                // Deadline or loss of authority: never acknowledge incomplete cleanup.
                step(Project { done: true, ..job }, state.runtime);
                if job.ambiguous != 0 {
                    if present & job.ambiguous == 0 {
                        if !job.empty_scan {
                            step(
                                Project {
                                    empty_scan: true,
                                    ..job
                                },
                                state.runtime,
                            );
                        }
                        step(job, state.runtime | (job.ambiguous << shift));
                    }
                    // A scan can report a stale prior service (even after its 404),
                    // a foreign ID, or the exact late commit. Only the latter
                    // supplies both a new identity and matching inspect labels.
                    for (id, owner) in [(0, Owner::Foreign), (4, Owner::Mine), (8, Owner::Mine)] {
                        if id > job.ambiguous || (id == job.ambiguous && present & id == 0) {
                            continue;
                        }
                        if owner == Owner::Mine && id == job.ambiguous {
                            step(
                                Project {
                                    ambiguous: 0,
                                    ledger: job.ledger | id,
                                    ..job
                                },
                                state.runtime,
                            );
                        } else if job.rejected.is_none() {
                            step(
                                Project {
                                    rejected: Some(owner),
                                    ..job
                                },
                                state.runtime,
                            );
                        }
                    }
                    if job.ledger & 12 == 0 {
                        continue;
                    }
                }
                if job.unconfirmed != 0 {
                    let key = job.unconfirmed;
                    assert_eq!(present & key, 0);
                    step(
                        Project {
                            ledger: job.ledger ^ key,
                            unconfirmed: 0,
                            ..job
                        },
                        state.runtime,
                    );
                } else {
                    let key = bit(7 - job.ledger.leading_zeros() as usize);
                    // A non-forcing busy dependency is represented by the transient edge.
                    assert_ne!(present & key, 0);
                    step(
                        Project {
                            unconfirmed: key,
                            ..job
                        },
                        state.runtime & !(key << shift),
                    );
                }
            }
        } else if job.ledger != 15 {
            step(
                Project {
                    submitted: true,
                    ..job
                },
                state.runtime,
            );
        } else if job.waits < 2 {
            step(
                Project {
                    waits: job.waits + 1,
                    ..job
                },
                state.runtime,
            );
        } else if !job.visible {
            step(
                Project {
                    visible: true,
                    ..job
                },
                state.runtime,
            );
        }
    }
    assert!(edges > 0 || state.jobs.iter().all(|j| j.done));
    edges
}

// Project attachment projection. Slots 0..2 are private front, back and
// cache, 3..4 services, 5..6 the pre-existing network and volume.
#[derive(Clone, Copy, Hash, Eq, PartialEq, Debug)]
struct Attachments {
    checked: u8,
    pulled: bool,
    runtime: u8,
    ledger: u8,
    closing: bool,
    visible: bool,
}

fn attachments(s: Attachments, seen: &mut HashSet<Attachments>) -> usize {
    const EXTERNAL: u8 = 0b1100000;
    if !seen.insert(s) {
        return 0;
    }
    assert_eq!(s.runtime & EXTERNAL, EXTERNAL);
    assert_eq!(s.ledger, s.runtime & !EXTERNAL);
    assert!(!s.pulled || s.checked >= 2);
    assert!(s.ledger == 0 || s.pulled);
    assert!(!s.visible || (!s.closing && s.ledger == 31 && s.checked == 4));
    let mut edges = 0;
    let mut step = |next: Attachments| {
        let removed = s.runtime & !next.runtime;
        if removed != 0 {
            assert!(s.closing && removed & !s.ledger == 0);
            if removed & 7 != 0 {
                assert_eq!(s.ledger & 24, 0);
            }
        }
        assert!(!s.closing || next.closing && next.runtime & !s.runtime == 0);
        assert_ne!(s, next);
        edges += 1 + attachments(next, seen);
    };
    if s.closing {
        let eligible = if s.ledger & 24 != 0 { 24 } else { 7 };
        for i in 0..5 {
            let key = bit(i);
            if s.ledger & eligible & key != 0 {
                step(Attachments {
                    runtime: s.runtime ^ key,
                    ledger: s.ledger ^ key,
                    ..s
                });
            }
        }
    } else {
        // Failed inspection, failed create, cancellation or ordinary down.
        step(Attachments {
            closing: true,
            visible: false,
            ..s
        });
        if s.checked < 2 || (s.ledger == 15 && s.checked < 4) {
            step(Attachments {
                checked: s.checked + 1,
                ..s
            });
        } else if !s.pulled {
            step(Attachments { pulled: true, ..s });
        } else if s.ledger != 31 {
            let key = bit(s.ledger.count_ones() as usize);
            assert!(key != 16 || s.checked == 4);
            step(Attachments {
                ledger: s.ledger | key,
                runtime: s.runtime | key,
                ..s
            });
        } else if !s.visible {
            step(Attachments { visible: true, ..s });
        }
    }
    assert!(edges > 0 || s.closing && s.ledger == 0);
    edges
}

mod build;

fn main() {
    build::check();
    let mut resources = HashSet::new();
    let resource_edges = attachments(
        Attachments {
            checked: 0,
            pulled: false,
            runtime: 96,
            ledger: 0,
            closing: false,
            visible: false,
        },
        &mut resources,
    );
    assert!(resources.iter().any(|s| s.visible));
    for checked in 0..=4 {
        assert!(resources
            .iter()
            .any(|s| s.closing && s.checked == checked && s.ledger == 0));
    }
    assert!(resources
        .iter()
        .any(|s| s.closing && s.checked == 3 && s.ledger == 15));
    println!(
        "attachments: {} states, {resource_edges} edges",
        resources.len()
    );
    let mut joint = HashSet::new();
    let project_edges = projects(Projects::default(), &mut joint);
    assert!(joint.iter().any(|s| s.jobs.iter().all(|j| j.visible)));
    assert!(joint.iter().any(|s| s.jobs[0].success && s.jobs[1].visible));
    assert!(joint
        .iter()
        .any(|s| s.jobs[0].closing && s.jobs[0].submitted && s.jobs[1].visible));
    for rejected in [Owner::Foreign, Owner::Mine] {
        assert!(joint.iter().any(|s| {
            let job = s.jobs[0];
            job.success && job.empty_scan && job.rejected == Some(rejected)
        }));
    }
    assert!(joint.iter().any(|s| {
        let job = s.jobs[0];
        job.done && job.explicit && job.ambiguous == 8 && job.empty_scan && job.ledger == 3
    }));
    println!("projects: {} states, {project_edges} edges", joint.len());
    let mut allocations = HashSet::new();
    let mut allocation_edges = 0;
    for mask in 0..8 {
        allocate(
            Allocation {
                phase: [Step::Fresh; 2],
                name: [0; 2],
                cancelled: [false; 2],
                retry: [false; 2],
                runtime: std::array::from_fn(|i| (mask & bit(i) != 0).then_some(2)),
            },
            &mut allocations,
            &mut allocation_edges,
        );
    }
    let terminals = allocations
        .iter()
        .filter(|s| s.phase == [Step::Done; 2])
        .count();
    assert!(allocations.iter().any(|s| s.phase == [Step::Attached; 2]));
    assert!(allocations
        .iter()
        .any(|s| s.phase == [Step::Done; 2] && s.name == [2; 2]));
    println!(
        "allocation: {} states, {allocation_edges} edges, {terminals} terminal states",
        allocations.len()
    );
    let initial = State {
        phase: Phase::Boot,
        eof: false,
        cancelled: false,
        next: 3,
        objects: [Owner::Missing; 3],
        ledger: 0,
        uncertain: 0,
        late: 0,
        cursor: 0,
        round: 0,
        deleted: 0,
    };
    let mut seen = HashSet::new();
    let edges = visit(initial, &mut seen, &mut HashSet::new());
    let terminal = seen.iter().filter(|s| s.phase == Phase::Done).count();
    assert!(terminal > 0);
    println!(
        "{} states, {edges} edges, {terminal} terminal states",
        seen.len()
    );
}
