use lan_mouse_ipc::EXIT_PERMISSION_MISSING;
use std::{
    io,
    process::{Child, Command},
    time::{Duration, Instant},
};

/// how long the daemon may take to release the mouse and all keys
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    PermissionMissing,
    /// another daemon is running, that we did not start
    RunsElsewhere,
    Exited,
}

/// Runs the daemon for as long as it is wanted.
pub struct Daemon {
    /// has to run until its stdin is closed
    command: Box<dyn Fn() -> Command>,
    wanted: bool,
    child: Option<Child>,
    stopping_since: Option<Instant>,
    retry_at: Option<Instant>,
    problem: Option<Problem>,
}

impl Daemon {
    pub fn new(command: impl Fn() -> Command + 'static) -> Self {
        Self {
            command: Box::new(command),
            wanted: true,
            child: None,
            stopping_since: None,
            retry_at: None,
            problem: None,
        }
    }

    pub fn wanted(&self) -> bool {
        self.wanted
    }

    pub fn set_wanted(&mut self, wanted: bool) {
        self.wanted = wanted;
        self.retry_at = None;
        self.problem = None;
    }

    pub fn running(&self) -> bool {
        self.child.is_some()
    }

    pub fn problem(&self) -> Option<Problem> {
        self.problem
    }

    /// For a daemon that runs but does not work.
    pub fn restart(&mut self, now: Instant) {
        if self.wanted && self.running() && self.stopping_since.is_none() {
            self.stopping_since = Some(now);
            self.problem = Some(Problem::Exited);
        }
    }

    /// The daemon answered, so whatever stopped the previous one is solved.
    pub fn is_up(&mut self) {
        self.problem = None;
    }

    /// Has to be called regularly. Returns whether the daemon was started.
    pub fn tick(&mut self, now: Instant, runs_elsewhere: impl Fn() -> bool) -> bool {
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(None) => {
                    if !self.wanted || self.stopping_since.is_some() {
                        // closes it, which asks the daemon to exit
                        child.stdin = None;
                        let since = *self.stopping_since.get_or_insert(now);
                        if now.duration_since(since) >= STOP_TIMEOUT {
                            let _ = child.kill();
                        }
                    }
                    return false;
                }
                status => {
                    self.child = None;
                    if self.stopping_since.take().is_none() {
                        let code = status.ok().flatten().and_then(|s| s.code());
                        self.failed(now, code);
                    }
                }
            }
        }
        if self.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        // also when it is off, which would not be true then
        if runs_elsewhere() {
            self.retry_at = Some(now + RETRY_INTERVAL);
            self.problem = Some(Problem::RunsElsewhere);
            return false;
        }
        if !self.wanted {
            self.retry_at = Some(now + RETRY_INTERVAL);
            self.problem = None;
            return false;
        }
        match self.spawn() {
            Ok(child) => self.child = Some(child),
            Err(_) => self.failed(now, None),
        }
        self.child.is_some()
    }

    fn spawn(&self) -> io::Result<Child> {
        (self.command)().spawn()
    }

    fn failed(&mut self, now: Instant, code: Option<i32>) {
        self.retry_at = Some(now + RETRY_INTERVAL);
        self.problem = Some(match code {
            Some(EXIT_PERMISSION_MISSING) => Problem::PermissionMissing,
            _ => Problem::Exited,
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn daemon(script: &'static str) -> Daemon {
        Daemon::new(move || {
            let mut command = Command::new("sh");
            command.args(["-c", script]).stdin(Stdio::piped());
            command
        })
    }

    /// Ticks without advancing the time until the process has exited.
    fn wait_for_exit(daemon: &mut Daemon, now: Instant) {
        let start = Instant::now();
        while daemon.running() {
            assert!(start.elapsed() < Duration::from_secs(5), "still running");
            std::thread::sleep(Duration::from_millis(5));
            daemon.tick(now, || false);
        }
    }

    #[test]
    fn turns_off_and_on() {
        let now = Instant::now();
        // exits when its stdin is closed, like the daemon
        let mut daemon = daemon("cat");
        assert!(daemon.tick(now, || false));
        assert!(!daemon.tick(now, || false), "started twice");
        assert!(daemon.running());

        daemon.set_wanted(false);
        wait_for_exit(&mut daemon, now);
        assert!(!daemon.tick(now + RETRY_INTERVAL * 2, || false));
        assert_eq!(daemon.problem(), None);

        daemon.set_wanted(true);
        assert!(daemon.tick(now, || false));
        // on again before it has exited
        daemon.set_wanted(false);
        daemon.tick(now, || false);
        daemon.set_wanted(true);
        let first = daemon.child.as_ref().unwrap().id();
        let start = Instant::now();
        while daemon.child.as_ref().is_none_or(|c| c.id() == first) {
            assert!(start.elapsed() < Duration::from_secs(5), "not restarted");
            daemon.tick(now, || false);
        }
        assert_eq!(daemon.problem(), None);
        daemon.set_wanted(false);
        wait_for_exit(&mut daemon, now);
    }

    #[test]
    fn kills_a_daemon_that_hangs() {
        let now = Instant::now();
        let mut daemon = daemon("exec sleep 60");
        daemon.tick(now, || false);
        daemon.set_wanted(false);
        daemon.tick(now, || false);
        std::thread::sleep(Duration::from_millis(50));
        daemon.tick(now + STOP_TIMEOUT / 2, || false);
        assert!(daemon.running());
        daemon.tick(now + STOP_TIMEOUT, || false);
        wait_for_exit(&mut daemon, now + STOP_TIMEOUT);
    }

    #[test]
    fn retries_after_a_problem() {
        for (script, problem) in [
            ("exit 77", Problem::PermissionMissing),
            ("exit 1", Problem::Exited),
        ] {
            let now = Instant::now();
            let mut daemon = daemon(script);
            assert!(daemon.tick(now, || false));
            wait_for_exit(&mut daemon, now);
            assert_eq!(daemon.problem(), Some(problem));
            assert!(!daemon.tick(now + RETRY_INTERVAL / 2, || false));
            assert!(daemon.tick(now + RETRY_INTERVAL, || false));
            // shown until the daemon is up, not just started
            assert_eq!(daemon.problem(), Some(problem));
            daemon.is_up();
            assert_eq!(daemon.problem(), None);
            daemon.set_wanted(false);
            wait_for_exit(&mut daemon, now);
        }
    }

    #[test]
    fn does_not_run_next_to_another_daemon() {
        let now = Instant::now();
        let mut daemon = daemon("cat");
        assert!(!daemon.tick(now, || true));
        assert_eq!(daemon.problem(), Some(Problem::RunsElsewhere));
        daemon.set_wanted(false);
        assert!(!daemon.tick(now, || true));
        assert_eq!(daemon.problem(), Some(Problem::RunsElsewhere));
        assert!(!daemon.tick(now + RETRY_INTERVAL, || false));
        assert_eq!(daemon.problem(), None);
        daemon.set_wanted(true);
        assert!(daemon.tick(now, || false));
        daemon.set_wanted(false);
        wait_for_exit(&mut daemon, now);
    }

    #[test]
    fn restarts_a_daemon_that_hangs() {
        let now = Instant::now();
        let mut daemon = daemon("exec sleep 60");
        daemon.tick(now, || false);
        let first = daemon.child.as_ref().unwrap().id();
        daemon.restart(now);
        let start = Instant::now();
        while daemon.child.as_ref().is_none_or(|c| c.id() == first) {
            assert!(start.elapsed() < Duration::from_secs(5), "not restarted");
            daemon.tick(now + STOP_TIMEOUT, || false);
        }
        assert_eq!(daemon.problem(), Some(Problem::Exited));
        daemon.set_wanted(false);
        daemon.tick(now, || false);
        wait_for_exit(&mut daemon, now + STOP_TIMEOUT);
    }
}
