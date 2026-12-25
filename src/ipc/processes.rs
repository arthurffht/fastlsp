//! Language servers as process trees: starting, measuring and ending them as a whole.
//!
//! The process fastlsp starts is often only a launcher. `pyright-langserver.exe` from pip, for
//! example, starts Python, which starts Node.js, which does all the work. Looking at the first
//! process alone would miss nearly all of the memory and leave the others running.

use std::collections::{HashSet, VecDeque};
use std::io;
#[cfg(unix)]
use std::time::Duration;

use tokio::process::{Child, Command};

use crate::daemon::logger::FileLogger;

/// Time that Unix processes have to exit after `SIGTERM` before they are killed.
#[cfg(unix)]
const TERMINATION_GRACE: Duration = Duration::from_millis(300);

/// Pause between two looks at whether a process group is gone.
#[cfg(unix)]
const TERMINATION_POLL: Duration = Duration::from_millis(10);

/// All processes belonging to one language server.
#[derive(Debug)]
pub struct ProcessTree {
    root: u32,
    /// Contains exactly the processes of this server, or `None` if it could not be set up.
    #[cfg(windows)]
    job: Option<super::windows::ChildJobObject>,
}

impl ProcessTree {
    /// Starts `cmd` as the root of a new process tree.
    ///
    /// On Windows, the tree is a job object of its own, joined before the process runs its
    /// first instruction, so that no descendant can escape it. On Unix, it is a process group.
    pub fn spawn(cmd: &mut Command, logger: &FileLogger) -> io::Result<(Child, Self)> {
        #[cfg(windows)]
        {
            let (child, job) = super::windows::spawn_in_job(cmd, logger)?;
            let root = child.id().unwrap_or_default();
            Ok((child, Self { root, job }))
        }
        #[cfg(unix)]
        {
            let _ = logger;
            cmd.process_group(0);
            #[cfg(target_os = "linux")]
            super::unix::end_with_daemon(cmd);
            let child = cmd.spawn()?;
            let root = child.id().unwrap_or_default();
            Ok((child, Self { root }))
        }
    }

    /// Process ID of the process that was started.
    pub fn root(&self) -> u32 {
        self.root
    }

    /// Ends every process of the tree. Unix processes are asked to with `SIGTERM`, and killed
    /// if any of them is left after a moment, whether or not the root is.
    ///
    /// The root counts as left until it is reaped, which is up to the caller.
    #[cfg_attr(
        windows,
        allow(clippy::unused_async, reason = "only Unix processes take their time")
    )]
    pub async fn end(&self) {
        #[cfg(unix)]
        {
            super::unix::terminate_process_group(self.root);
            let all_gone = async {
                while super::unix::process_group_exists(self.root) {
                    tokio::time::sleep(TERMINATION_POLL).await;
                }
            };
            if tokio::time::timeout(TERMINATION_GRACE, all_gone)
                .await
                .is_ok()
            {
                return;
            }
        }
        self.kill();
    }

    /// Ends every process of the tree without giving any a chance to object.
    pub fn kill(&self) {
        #[cfg(windows)]
        match &self.job {
            Some(job) => job.terminate(),
            None => super::windows::terminate_process_tree(self.root),
        }
        #[cfg(unix)]
        super::unix::force_kill_process_group(self.root);
    }
}

/// Memory and parents of the running processes at one point in time.
///
/// Capturing it once is much cheaper than looking for the processes of each server separately.
/// It blocks for some milliseconds.
pub struct ProcessTable {
    parents: Vec<(u32, u32)>,
    #[cfg(all(unix, not(target_os = "linux")))]
    resident: std::collections::HashMap<u32, u64>,
}

impl ProcessTable {
    pub fn capture() -> Self {
        #[cfg(windows)]
        {
            Self {
                parents: super::windows::snapshot_process_parents(),
            }
        }
        #[cfg(target_os = "linux")]
        {
            Self {
                parents: super::unix::snapshot_process_parents(),
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let processes = super::unix::list_processes();
            Self {
                parents: processes.iter().map(|p| (p.pid, p.parent)).collect(),
                resident: processes.iter().map(|p| (p.pid, p.resident)).collect(),
            }
        }
    }

    /// Returns the resident memory of all processes of `tree` in bytes, or `None` if none of
    /// them is running.
    pub fn resident_bytes(&self, tree: &ProcessTree) -> Option<u64> {
        #[cfg(windows)]
        if let Some(job) = &tree.job {
            // Also knows processes whose parent has already exited.
            return sum_known(job.process_ids().into_iter().map(|pid| self.resident(pid)));
        }
        self.resident_bytes_below(tree.root)
    }

    /// Returns the resident memory of the process `root` and all its descendants in bytes, or
    /// `None` if none of them is running.
    pub fn resident_bytes_below(&self, root: u32) -> Option<u64> {
        let descendants = collect_descendant_pids(root, &self.parents);
        let pids = descendants.into_iter().chain([root]);
        sum_known(pids.map(|pid| self.resident(pid)))
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn resident(&self, pid: u32) -> Option<u64> {
        super::process_rss_bytes(pid)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn resident(&self, pid: u32) -> Option<u64> {
        self.resident.get(&pid).copied()
    }
}

/// Sums the known values. Processes that ended in the meantime have none.
fn sum_known(values: impl Iterator<Item = Option<u64>>) -> Option<u64> {
    values.flatten().fold(None, |sum: Option<u64>, value| {
        Some(sum.unwrap_or(0).saturating_add(value))
    })
}

/// Computes all transitive descendant PIDs of `root_pid` from `(pid, parent_pid)` pairs,
/// returned in leaves-first order so children are terminated before their parents.
pub fn collect_descendant_pids(root_pid: u32, pairs: &[(u32, u32)]) -> Vec<u32> {
    let mut visited = HashSet::new();
    visited.insert(root_pid);

    let mut queue = VecDeque::new();
    queue.push_back(root_pid);

    let mut bfs_order = Vec::new();
    while let Some(current) = queue.pop_front() {
        for &(pid, parent_pid) in pairs {
            if parent_pid == current && pid != 0 && visited.insert(pid) {
                bfs_order.push(pid);
                queue.push_back(pid);
            }
        }
    }

    bfs_order.reverse();
    bfs_order
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    #[test]
    fn collects_descendant_pids_leaves_first_and_handles_cycles() {
        let pairs = vec![
            (100, 1),
            (200, 100),
            (201, 100),
            (300, 200),
            (301, 201),
            // Unrelated process
            (999, 1),
            // Synthetic cycle to verify termination safety
            (400, 300),
            (300, 400),
        ];
        let descendants = collect_descendant_pids(100, &pairs);
        assert_eq!(descendants.len(), 5);
        assert!(!descendants.contains(&100));
        assert!(!descendants.contains(&999));
        // Leaf 400 must appear before its parent 300, and 300 before 200.
        let pos = |p: u32| descendants.iter().position(|&x| x == p).unwrap();
        assert!(pos(400) < pos(300));
        assert!(pos(300) < pos(200));
        assert!(pos(301) < pos(201));
    }

    #[test]
    fn sums_skip_processes_that_are_gone() {
        assert_eq!(
            sum_known([None, Some(2), None, Some(3)].into_iter()),
            Some(5)
        );
        assert_eq!(sum_known([None, None].into_iter()), None);
        assert_eq!(sum_known(std::iter::empty()), None);
    }

    /// Starts a launcher that keeps waiting for a child process of its own.
    fn spawn_launcher() -> (Child, ProcessTree) {
        #[cfg(windows)]
        let mut cmd = {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/c", "ping -n 60 127.0.0.1"]);
            cmd
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut cmd = Command::new("sh");
            // The second command keeps the shell from replacing itself with `sleep`.
            cmd.args(["-c", "sleep 60; true"]);
            cmd
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        ProcessTree::spawn(&mut cmd, &FileLogger::noop()).expect("spawn launcher")
    }

    fn wait_for_descendant(root: u32) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let table = ProcessTable::capture();
            let descendants = collect_descendant_pids(root, &table.parents);
            // Windows may attach a console host to the launcher as well.
            for pid in descendants {
                if table.resident(pid).is_some_and(|bytes| bytes > 0) {
                    return pid;
                }
            }
            assert!(Instant::now() < deadline, "the launcher has no child");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The launcher exits at once, but its child ignores `SIGTERM`.
    #[cfg(unix)]
    #[tokio::test]
    async fn hung_descendants_of_an_exited_root_are_killed() {
        use crate::ipc::unix::process_group_exists;
        use tokio::io::AsyncReadExt;

        let mut cmd = Command::new("sh");
        // Ignored signals stay ignored in child processes.
        cmd.args(["-c", "trap '' TERM; sleep 60 &"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let (mut root, tree) = ProcessTree::spawn(&mut cmd, &FileLogger::noop()).expect("spawn");
        let mut output = root.stdout.take().expect("stdout");
        root.wait().await.expect("reap root");
        assert!(process_group_exists(tree.root()), "the child is running");

        let started = Instant::now();
        tree.end().await;
        assert!(started.elapsed() >= TERMINATION_GRACE);
        // The output ends with the last process that could write to it.
        let mut written = Vec::new();
        let ended = output.read_to_end(&mut written);
        tokio::time::timeout(Duration::from_secs(30), ended)
            .await
            .expect("descendant survived")
            .expect("read output");
    }

    #[tokio::test]
    async fn memory_covers_descendants_and_ending_one_tree_spares_the_others() {
        let (mut first_child, first) = spawn_launcher();
        let (mut second_child, second) = spawn_launcher();
        let descendant = wait_for_descendant(first.root());
        wait_for_descendant(second.root());

        let table = ProcessTable::capture();
        let root_only = table.resident(first.root()).expect("launcher memory");
        let whole = table.resident_bytes(&first).expect("tree memory");
        assert!(whole > root_only, "{whole} vs. {root_only}");
        // Both ways of finding the processes agree that there is more than the launcher.
        assert!(table.resident_bytes_below(first.root()) > Some(root_only));

        first.kill();
        first_child.wait().await.expect("reap launcher");
        let deadline = Instant::now() + Duration::from_secs(30);
        while ProcessTable::capture()
            .parents
            .iter()
            .any(|(pid, parent)| *pid == descendant && *parent == first.root())
        {
            assert!(Instant::now() < deadline, "descendant survived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            matches!(second_child.try_wait(), Ok(None)),
            "ending one tree must not affect another"
        );
        assert!(ProcessTable::capture().resident_bytes(&second).is_some());
        second.kill();
        second_child.wait().await.expect("reap launcher");
    }
}
