// SPDX-License-Identifier: FSL-1.1-ALv2
//! Docker's own account of which containers of a workload ran at the same time.

use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

pub struct Watch {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Watch {
    /// Follows the start and die events from now on (the daemon keeps only a short history).
    pub fn start(workload: &str) -> Self {
        let mut child = Command::new("docker")
            .args(["events", "--filter", "type=container"])
            .args(["--filter", &format!("label=engine.workload={workload}")])
            .args(["--filter", "event=start", "--filter", "event=die"])
            .args(["--format", "{{.Action}} {{.Actor.ID}}"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        std::thread::spawn(move || {
            out.lines().map_while(Result::ok).for_each(|line| sink.lock().unwrap().push(line));
        });
        Self { child, lines }
    }

    /// `(most containers running at once, starts)` so far, in the order things happened.
    pub fn most_at_once(&self) -> (usize, usize) {
        std::thread::sleep(std::time::Duration::from_millis(500)); // let the stream catch up
        let mut up = HashSet::new();
        let (mut most, mut starts) = (0, 0);
        for line in self.lines.lock().unwrap().iter() {
            match line.split_once(' ') {
                Some(("start", id)) => {
                    up.insert(id.to_owned());
                    starts += 1;
                }
                Some((_, id)) => {
                    up.remove(id);
                }
                None => {}
            }
            most = most.max(up.len());
        }
        (most, starts)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
