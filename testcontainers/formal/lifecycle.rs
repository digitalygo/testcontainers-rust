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
    objects: [Owner; 3], // container, network, volume; allocate in reverse order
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
        let k = self.next.saturating_sub(1);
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
                        next: k,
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

fn main() {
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
