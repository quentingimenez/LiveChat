//! Which processes to capture, one loopback each.
//!
//! Windows captures a process with its whole tree of children (process
//! loopback has no "this process only" mode). Applications are often a tree
//! of processes of one executable (a browser, Discord), and launchers start
//! games as their children. The plan keeps one capture per application and
//! never captures the same sound twice:
//!
//! - never the overlay's own tree (its soundboard has lane A2), nor any of
//!   its ancestors, whose tree would contain the overlay;
//! - a process whose tree holds an audio process of another executable is
//!   left out: the child is captured on its own, under its own name (a game
//!   started by its launcher);
//! - a process under an ancestor of the same executable that is captured
//!   is left out: the ancestor's capture already holds it.
//!
//! Process ids may be reused: an ancestor chain stops at the first loop and
//! after a bounded depth.

use std::collections::HashMap;

/// One running process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub pid: u32,
    /// Its parent when it started (that process may be gone, or the id
    /// reused).
    pub parent: u32,
    /// The executable: its full path when known, else its file name.
    pub key: String,
}

/// The processes to capture, in the order of `audio`: `audio` holds the
/// processes with an audio session, `own` is the overlay's process.
pub fn plan_captures(processes: &[Process], audio: &[u32], own: u32) -> Vec<u32> {
    let by_pid: HashMap<u32, &Process> = processes.iter().map(|p| (p.pid, p)).collect();
    let own_line = ancestors(&by_pid, own);
    let mut sounding: Vec<u32> = Vec::new();
    for &pid in audio {
        if by_pid.contains_key(&pid) && !sounding.contains(&pid) {
            sounding.push(pid);
        }
    }
    let lines: HashMap<u32, Vec<u32>> = sounding
        .iter()
        .map(|&pid| (pid, ancestors(&by_pid, pid)))
        .collect();
    let line = |pid: u32| lines.get(&pid).map(Vec::as_slice).unwrap_or_default();
    let key = |pid: u32| by_pid.get(&pid).map(|p| p.key.to_lowercase());
    // Candidates: outside the overlay's line, holding no audio process of
    // another executable.
    let candidates: Vec<u32> = sounding
        .iter()
        .copied()
        .filter(|&pid| pid != own && !line(pid).contains(&own) && !own_line.contains(&pid))
        .filter(|&pid| {
            !sounding
                .iter()
                .any(|&other| other != pid && line(other).contains(&pid) && key(other) != key(pid))
        })
        .collect();
    // A candidate under a candidate of its executable is inside that one's
    // capture. Two processes that look like each other's ancestors (reused
    // ids) keep the lowest id.
    candidates
        .iter()
        .copied()
        .filter(|&pid| {
            !line(pid).iter().any(|&ancestor| {
                candidates.contains(&ancestor)
                    && key(ancestor) == key(pid)
                    && (!line(ancestor).contains(&pid) || ancestor < pid)
            })
        })
        .collect()
}

/// Deepest number of ancestors followed.
const MAX_DEPTH: usize = 64;

/// The known ancestors of `pid`, nearest first, stopping at the first
/// unknown or repeated id.
fn ancestors(by_pid: &HashMap<u32, &Process>, pid: u32) -> Vec<u32> {
    let mut line = Vec::new();
    let mut current = pid;
    while line.len() < MAX_DEPTH {
        let Some(parent) = by_pid.get(&current).map(|p| p.parent) else {
            break;
        };
        if parent == pid || line.contains(&parent) || !by_pid.contains_key(&parent) {
            break;
        }
        line.push(parent);
        current = parent;
    }
    line
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use proptest::prelude::*;

    use super::*;

    const OWN: u32 = 500;
    const EXPLORER: u32 = 10;

    fn process(pid: u32, parent: u32, key: &str) -> Process {
        Process {
            pid,
            parent,
            key: key.to_owned(),
        }
    }

    /// The desktop: explorer starts the overlay (with its WebView2 tree),
    /// Discord (a tree of Discord processes) and a launcher that started a
    /// game.
    fn desktop() -> Vec<Process> {
        vec![
            process(4, 0, "System"),
            process(EXPLORER, 4, r"C:\Windows\explorer.exe"),
            process(OWN, EXPLORER, r"C:\LiveChat\lc-overlay.exe"),
            process(501, OWN, r"C:\WebView2\msedgewebview2.exe"),
            process(502, 501, r"C:\WebView2\msedgewebview2.exe"),
            process(600, EXPLORER, r"C:\Discord\Discord.exe"),
            process(601, 600, r"C:\Discord\Discord.exe"),
            process(602, 600, r"C:\Discord\Discord.exe"),
            process(700, EXPLORER, r"C:\Launcher\launcher.exe"),
            process(701, 700, r"C:\Games\game.exe"),
        ]
    }

    #[test]
    fn each_application_is_captured_once() {
        assert_eq!(plan_captures(&desktop(), &[601, 701], OWN), vec![601, 701]);
    }

    #[test]
    fn the_overlay_tree_is_never_captured() {
        assert_eq!(
            plan_captures(&desktop(), &[OWN, 501, 502], OWN),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn an_ancestor_of_the_overlay_is_never_captured() {
        // Its tree would hold the overlay, soundboard included.
        assert_eq!(plan_captures(&desktop(), &[EXPLORER, 601], OWN), vec![601]);
    }

    #[test]
    fn a_child_of_the_same_executable_is_covered_by_its_captured_parent() {
        assert_eq!(plan_captures(&desktop(), &[600, 601, 602], OWN), vec![600]);
    }

    #[test]
    fn a_launcher_making_sound_leaves_its_game_to_its_own_capture() {
        assert_eq!(plan_captures(&desktop(), &[700, 701], OWN), vec![701]);
        // Alone, the launcher is captured.
        assert_eq!(plan_captures(&desktop(), &[700], OWN), vec![700]);
    }

    #[test]
    fn a_child_of_a_left_out_parent_of_its_executable_is_captured() {
        // 600 is left out (its tree holds the game), so 601 is not covered.
        let mut processes = desktop();
        processes.push(process(800, 600, r"C:\Games\game.exe"));
        assert_eq!(
            plan_captures(&processes, &[600, 601, 800], OWN),
            vec![601, 800]
        );
    }

    #[test]
    fn system_sounds_and_unknown_processes_are_left_out() {
        // Session of process 0 (system sounds), and a process gone since.
        assert_eq!(plan_captures(&desktop(), &[0, 9_999, 601], OWN), vec![601]);
    }

    #[test]
    fn executables_compare_without_case() {
        let processes = vec![
            process(1, 0, r"C:\App\APP.EXE"),
            process(2, 1, r"c:\app\app.exe"),
        ];
        assert_eq!(plan_captures(&processes, &[1, 2], OWN), vec![1]);
    }

    #[test]
    fn duplicate_sessions_give_one_capture() {
        assert_eq!(
            plan_captures(&desktop(), &[701, 701, 601, 701], OWN),
            vec![701, 601]
        );
    }

    #[test]
    fn a_loop_of_reused_ids_ends() {
        // 1 and 2 each look like the other's parent: each holds an audio
        // process of another executable, so neither is captured; 3 is its
        // own parent and has no ancestor.
        let processes = vec![
            process(1, 2, "a.exe"),
            process(2, 1, "b.exe"),
            process(3, 3, "c.exe"),
        ];
        assert_eq!(plan_captures(&processes, &[1, 2, 3], OWN), vec![3]);
    }

    #[test]
    fn a_loop_of_one_executable_keeps_its_lowest_id() {
        // 7 and 9 look like each other's parent: one capture, the lowest id.
        let processes = vec![process(7, 9, "a.exe"), process(9, 7, "a.exe")];
        assert_eq!(plan_captures(&processes, &[9, 7], OWN), vec![7]);
    }

    /// The line `super::ancestors` gives for `pid`.
    fn line_of(processes: &[Process], pid: u32) -> Vec<u32> {
        let by_pid = processes.iter().map(|p| (p.pid, p)).collect();
        super::ancestors(&by_pid, pid)
    }

    #[test]
    fn a_line_stops_at_an_unknown_parent_a_repeated_id_or_the_depth_limit() {
        // System's parent (0) is not running: not in the line.
        assert_eq!(line_of(&desktop(), 502), vec![501, OWN, EXPLORER, 4]);
        // A loop through the process itself, a loop above it, its own parent.
        let looped = vec![
            process(1, 2, "a.exe"),
            process(2, 1, "b.exe"),
            process(5, 6, "c.exe"),
            process(6, 7, "c.exe"),
            process(7, 6, "c.exe"),
            process(3, 3, "d.exe"),
        ];
        assert_eq!(line_of(&looped, 1), vec![2]);
        assert_eq!(line_of(&looped, 5), vec![6, 7]);
        assert_eq!(line_of(&looped, 3), Vec::<u32>::new());
        // A chain of 100: the nearest MAX_DEPTH ancestors only.
        let chain: Vec<Process> = (1..=100)
            .map(|pid| process(pid, pid - 1, "e.exe"))
            .collect();
        let nearest: Vec<u32> = (100 - MAX_DEPTH as u32..100).rev().collect();
        assert_eq!(line_of(&chain, 100), nearest);
    }

    /// Ancestors of `pid` in `processes` (bounded, loop-safe).
    fn ancestors(processes: &[Process], pid: u32) -> Vec<u32> {
        let mut chain = Vec::new();
        let mut seen = HashSet::from([pid]);
        let mut current = pid;
        while let Some(parent) = processes
            .iter()
            .find(|p| p.pid == current)
            .map(|p| p.parent)
        {
            if !seen.insert(parent) || processes.iter().all(|p| p.pid != parent) {
                break;
            }
            chain.push(parent);
            current = parent;
        }
        chain
    }

    fn forest() -> impl Strategy<Value = (Vec<Process>, Vec<u32>, u32)> {
        (2usize..24).prop_flat_map(|count| {
            (
                prop::collection::vec((0..count as u32, 0u8..4), count),
                prop::collection::vec(1..=count as u32, 0..10),
                1..=count as u32,
            )
                .prop_map(|(links, audio, own)| {
                    let processes = links
                        .into_iter()
                        .enumerate()
                        .map(|(index, (parent, exe))| {
                            let pid = index as u32 + 1;
                            // Parents mostly earlier: a forest with a few loops.
                            process(pid, parent, &format!("exe{exe}.exe"))
                        })
                        .collect();
                    (processes, audio, own)
                })
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1024))]

        /// Every audio process ends up captured exactly once (its own
        /// capture or an ancestor's of its executable), except the
        /// overlay's tree; nothing captured contains the overlay; no
        /// capture holds another, unless both run one executable's tree.
        #[test]
        fn plans_capture_each_sound_once((processes, audio, own) in forest()) {
            let plan = plan_captures(&processes, &audio, own);
            let unique: HashSet<u32> = plan.iter().copied().collect();
            prop_assert_eq!(unique.len(), plan.len(), "duplicate capture");
            for pid in &plan {
                prop_assert!(audio.contains(pid), "{pid} has no session");
                prop_assert!(*pid != own && !ancestors(&processes, *pid).contains(&own));
                prop_assert!(!ancestors(&processes, own).contains(pid), "{pid} holds the overlay");
                // No other captured process inside this capture.
                for other in &plan {
                    prop_assert!(!ancestors(&processes, *other).contains(pid), "{pid} holds {other}");
                }
            }
            // An audio process outside the overlay's line, with no audio
            // process of another executable under it, is heard: captured,
            // or inside the capture of an ancestor of its executable.
            let key = |pid: u32| processes.iter().find(|p| p.pid == pid).map(|p| p.key.clone());
            for &pid in &audio {
                let Some(own_key) = key(pid) else { continue };
                let line = ancestors(&processes, pid);
                if pid == own || line.contains(&own) || ancestors(&processes, own).contains(&pid) {
                    continue;
                }
                let holds_other = audio.iter().any(|&other| {
                    other != pid
                        && ancestors(&processes, other).contains(&pid)
                        && key(other).is_some_and(|other_key| other_key != own_key)
                });
                if holds_other {
                    continue;
                }
                let covered = line
                    .iter()
                    .any(|ancestor| plan.contains(ancestor) && key(*ancestor) == Some(own_key.clone()));
                prop_assert!(plan.contains(&pid) || covered, "{pid} is not heard");
            }
        }
    }
}
