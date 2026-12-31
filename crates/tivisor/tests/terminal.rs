//! The terminal is as before, however a command that uses it ends (chapter 5 of the serial
//! console).
//!
//! Each test has a process that is the shell of a new terminal, and that starts a job which uses
//! the [`Terminal`].

use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::mem::zeroed;
use std::os::fd::{AsFd, AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio, exit};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use std::{env, io, iter, panic, ptr, thread};

use tivisor::terminal::{Charset, Keys, Terminal, TerminalError};

/// Longer than everything on a busy host.
const TIMEOUT: Duration = Duration::from_secs(300);
/// The name of the function that the shell runs.
const SCENARIO: &str = "TIVISOR_TEST_SCENARIO";
/// The [`Shift`] of a job.
const SHIFT: &str = "TIVISOR_TEST_SHIFT";
/// All signals that the terminal handles.
const SIGNALS: [libc::c_int; 6] = [
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGTERM,
    libc::SIGTSTP,
    libc::SIGCONT,
];
/// What the terminal gets at the end.
const RESET_END: &[u8] = b"\x1b[?2004l\x1b>\r";

macro_rules! scenarios {
    ($($name:ident,)*) => {
        $(#[test]
        fn $name() {
            run(stringify!($name));
        })*

        /// The process of the shell.
        #[test]
        #[ignore = "only for the other tests"]
        fn shell_process() {
            let name = env::var(SCENARIO).unwrap();
            $(if name == stringify!($name) {
                return scenario::$name(Shell::new());
            })*
            panic!("unknown scenario {name}");
        }
    };
}

scenarios! {
    leaving_restores_the_terminal,
    signals_restore_the_terminal,
    a_panic_restores_the_terminal_before_its_message,
    a_stopped_job_leaves_the_terminal_to_the_shell,
    after_a_stop_the_firmware_restarts_the_screen_again,
    a_job_that_was_stopped_at_once_takes_the_terminal_again,
    a_stopped_job_can_be_ended_in_the_background,
    a_job_that_starts_in_the_background_waits_for_the_foreground,
    a_job_that_ends_in_the_background_changes_nothing,
    a_job_stops_although_the_shell_ignores_that_signal,
    a_stop_in_the_middle_of_a_sequence_does_not_leave_its_rest,
    a_pause_in_the_middle_of_a_sequence_does_not_leave_its_rest,
    a_job_in_the_background_does_not_use_the_terminal,
    a_pasted_text_does_not_reach_the_shell,
    a_job_that_no_shell_controls_is_not_stopped,
    closing_the_window_ends_the_job,
    a_killed_job_can_be_repaired_with_the_documented_command,
    a_terminal_that_takes_nothing_is_restored,
    unread_input_does_not_reach_the_shell,
    the_end_waits_for_a_gap_in_the_input,
    input_during_the_end_does_not_reach_the_shell,
    the_other_screen_is_left_only_if_it_is_shown,
    only_a_terminal_can_be_used,
}

/// Runs one of the scenarios in a new session.
fn run(name: &str) {
    let mut command = this_test("shell_process");
    command.env(SCENARIO, name).stdin(Stdio::null());
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let new_session = || {
        // SAFETY: the calls have no memory operand.
        unsafe {
            libc::setsid();
            for signal in [libc::SIGHUP, libc::SIGTTOU, libc::SIGTTIN] {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
        Ok(())
    };
    // SAFETY: all of these functions may be called between `fork` and `exec`.
    unsafe { command.pre_exec(new_session) };
    let output = command.output().unwrap();
    let text = |data| String::from_utf8_lossy(data).into_owned();
    assert!(
        output.status.success(),
        "{}\n{}",
        text(&output.stdout),
        text(&output.stderr)
    );
}

/// This program with only one of the ignored tests.
fn this_test(name: &str) -> Command {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
        .arg(name)
        .env("RUST_BACKTRACE", "0");
    command
}

fn wait_until(what: &str, mut is_true: impl FnMut() -> bool) {
    let start = Instant::now();
    while !is_true() {
        assert!(start.elapsed() < TIMEOUT, "not true in time: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn settings(tty: &File) -> libc::termios {
    // SAFETY: the pointer is valid, and all-zero settings too.
    unsafe {
        let mut settings = zeroed();
        assert_eq!(libc::tcgetattr(tty.as_raw_fd(), &mut settings), 0);
        settings
    }
}

fn change(tty: &File, settings: &libc::termios) {
    // SAFETY: the pointer is valid.
    let result = unsafe { libc::tcsetattr(tty.as_raw_fd(), libc::TCSANOW, settings) };
    assert_eq!(result, 0);
}

fn is_equal(a: &libc::termios, b: &libc::termios) -> bool {
    let flags = |s: &libc::termios| (s.c_iflag, s.c_oflag, s.c_cflag, s.c_lflag, s.c_cc);
    flags(a) == flags(b)
}

fn is_raw(settings: &libc::termios) -> bool {
    let line = libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN;
    let input = libc::ICRNL | libc::IXON | libc::ISTRIP;
    settings.c_lflag & line == 0
        && settings.c_iflag & input == 0
        && settings.c_oflag & libc::OPOST == 0
}

/// The shell of a terminal, and also the window that shows it.
struct Shell {
    window: Option<File>,
    tty: File,
    /// The settings that jobs get.
    before: libc::termios,
    shown: Arc<Mutex<Vec<u8>>>,
}

impl Shell {
    fn new() -> Self {
        let (mut window, mut tty) = (0, 0);
        // SAFETY: the first two pointers are valid, and the others may be null. Both descriptors
        // are new and have no other owner.
        let (window, tty) = unsafe {
            let null = ptr::null_mut();
            let result = libc::openpty(
                &mut window,
                &mut tty,
                null,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            assert_eq!(result, 0);
            assert_eq!(libc::ioctl(tty, libc::TIOCSCTTY, 0), 0);
            let size = libc::winsize {
                ws_row: 50,
                ws_col: 200,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(libc::ioctl(tty, libc::TIOCSWINSZ, &size), 0);
            (File::from_raw_fd(window), File::from_raw_fd(tty))
        };
        // Different from what a program would choose without looking.
        let mut before = settings(&tty);
        before.c_cc[libc::VERASE] = 0x15;
        before.c_lflag &= !libc::ECHOK;
        before.c_iflag |= libc::IUTF8;
        change(&tty, &before);
        // The jobs must not keep the terminal open after the test closed it.
        for file in [&window, &tty] {
            // SAFETY: the call has no memory operand.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        Self {
            window: Some(window),
            tty,
            before,
            shown: Arc::default(),
        }
    }

    /// Lets the window show everything from now on.
    fn show(&self) {
        let mut window = self.window.as_ref().unwrap().try_clone().unwrap();
        let shown = Arc::clone(&self.shown);
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(length @ 1..) = window.read(&mut buffer) {
                shown.lock().unwrap().extend(&buffer[..length]);
            }
        });
    }

    /// Shows the output in this thread, until the window has got this.
    fn show_until(&self, end: &[u8]) -> Vec<u8> {
        let mut window = self.window.as_ref().unwrap();
        let start = Instant::now();
        let mut shown = Vec::new();
        let mut buffer = [0; 4096];
        while !shown.ends_with(end) {
            let mut file = libc::pollfd {
                fd: window.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: the pointer is valid for one entry.
            if unsafe { libc::poll(&mut file, 1, 1000) } == 1 {
                let length = window.read(&mut buffer).unwrap();
                shown.extend(&buffer[..length]);
            }
            assert!(
                start.elapsed() < TIMEOUT,
                "{} bytes without the end: {}",
                shown.len(),
                tail(&shown)
            );
        }
        shown
    }

    /// Drops what the window has not got yet.
    fn drop_output(&self) {
        // SAFETY: the call has no memory operand.
        unsafe { libc::tcflush(self.tty.as_raw_fd(), libc::TCOFLUSH) };
    }

    fn type_keys(&self, keys: &[u8]) {
        self.window.as_ref().unwrap().write_all(keys).unwrap();
    }

    /// How often the window has got this.
    fn count(&self, text: &[u8]) -> usize {
        let shown = self.shown.lock().unwrap();
        shown.windows(text.len()).filter(|w| *w == text).count()
    }

    fn give_terminal_to(&self, group: libc::pid_t) {
        // SAFETY: the call has no memory operand.
        let result = unsafe { libc::tcsetpgrp(self.tty.as_raw_fd(), group) };
        assert_eq!(result, 0);
    }

    fn take_terminal(&self) {
        // SAFETY: the call has no memory operand.
        self.give_terminal_to(unsafe { libc::getpgrp() });
    }

    /// What a shell has for its own prompt.
    fn show_prompt(&self) -> libc::termios {
        let mut prompt = self.before;
        prompt.c_lflag &= !(libc::ICANON | libc::ECHO);
        self.take_terminal();
        change(&self.tty, &prompt);
        prompt
    }

    fn start(&self) -> Job {
        self.start_with(&Options::default())
    }

    #[expect(clippy::zombie_processes, reason = "`Job::wait` waits for it")]
    fn start_with(&self, options: &Options) -> Job {
        let mut command = this_test("job_process");
        let terminal = || Stdio::from(self.tty.try_clone().unwrap());
        command.stdin(match options.has_no_input {
            true => Stdio::null(),
            false => terminal(),
        });
        command.stdout(terminal()).stderr(Stdio::piped());
        let Shift { unit, count } = options.shift;
        command.env(SHIFT, format!("{unit} {count}"));
        let Options {
            is_background,
            ignores_hangup,
            is_orphan,
            has_own_session,
            ignores_background,
            ..
        } = *options;
        let prepare = move || {
            // SAFETY: the pointers are valid or may be null, and the set is initialized before it
            // is used.
            unsafe {
                if has_own_session {
                    libc::setsid();
                } else {
                    libc::setpgid(0, 0);
                }
                if !is_background && !has_own_session {
                    // SIGTTOU is still ignored.
                    libc::tcsetpgrp(1, libc::getpgrp());
                }
                let parent = libc::getpid();
                if is_orphan && libc::fork() != 0 {
                    libc::_exit(0);
                }
                // If it was already stopped when its parent ends, the kernel would continue it.
                while is_orphan && libc::getppid() == parent {
                    libc::usleep(1000);
                }
                // A shell without jobs lets its commands in the background ignore some of them.
                for signal in [libc::SIGTSTP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM] {
                    libc::signal(signal, libc::SIG_DFL);
                }
                if !ignores_hangup {
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                }
                // The first thread of the job is not the one with the terminal.
                let mut set = zeroed();
                libc::sigemptyset(&mut set);
                for signal in SIGNALS {
                    libc::sigaddset(&mut set, signal);
                }
                for signal in [libc::SIGTTOU, libc::SIGTTIN] {
                    if ignores_background {
                        libc::sigaddset(&mut set, signal);
                    } else {
                        libc::signal(signal, libc::SIG_DFL);
                    }
                }
                libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut());
            }
            Ok(())
        };
        // SAFETY: all of these functions may be called between `fork` and `exec`.
        unsafe { command.pre_exec(prepare) };
        let mut child = command.spawn().unwrap();
        let (sender, lines) = mpsc::channel();
        let errors = BufReader::new(child.stderr.take().unwrap());
        thread::spawn(move || {
            for line in errors.lines().map_while(Result::ok) {
                let _ = sender.send(line);
            }
        });
        Job {
            group: child.id() as libc::pid_t,
            lines,
            has_ended: false,
        }
    }

    /// Waits until the job has the terminal, and checks the settings.
    fn start_until_open(&self) -> Job {
        let job = self.start();
        job.expect("open");
        assert!(is_raw(&settings(&self.tty)));
        job
    }

    fn assert_restored(&self) {
        assert!(is_equal(&settings(&self.tty), &self.before));
        // SAFETY: the call has no memory operand.
        let flags = unsafe { libc::fcntl(self.tty.as_raw_fd(), libc::F_GETFL) };
        assert_eq!(flags & libc::O_NONBLOCK, 0);
    }

    /// How much input the next program would get.
    fn unread(&self) -> libc::c_int {
        let mut length = -1;
        // SAFETY: the pointer is valid.
        let result = unsafe { libc::ioctl(self.tty.as_raw_fd(), libc::FIONREAD, &mut length) };
        assert_eq!(result, 0);
        length
    }

    fn wait_for_reset(&self, count: usize) {
        wait_until("the screen is reset", || self.count(RESET_END) == count);
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if thread::panicking() {
            let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
            eprintln!("the window got {} bytes: {}", shown.len(), tail(&shown));
        }
    }
}

/// The end of an output, for a message.
fn tail(shown: &[u8]) -> String {
    let start = shown.len().saturating_sub(1000);
    shown[start..].escape_ascii().to_string()
}

/// Characters among the units of [`FILLING`], which move the units after them.
#[derive(Debug, Clone, Copy, Default)]
struct Shift {
    /// They are in front of this unit.
    unit: usize,
    count: usize,
}

#[derive(Default)]
struct Options {
    is_background: bool,
    has_no_input: bool,
    ignores_hangup: bool,
    /// Its parent has ended, so no shell controls it.
    is_orphan: bool,
    has_own_session: bool,
    /// As with a shell that has not reset them.
    ignores_background: bool,
    /// For the output of `f`.
    shift: Shift,
}

/// How a job has changed.
#[derive(Debug, PartialEq, Eq)]
enum Change {
    Stopped(libc::c_int),
    Exited(libc::c_int),
    Killed(libc::c_int),
}

struct Job {
    group: libc::pid_t,
    /// What it reports.
    lines: mpsc::Receiver<String>,
    has_ended: bool,
}

impl Job {
    fn expect(&self, line: &str) {
        assert_eq!(self.lines.recv_timeout(TIMEOUT).as_deref(), Ok(line));
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: the call has no memory operand.
        assert_eq!(unsafe { libc::kill(-self.group, signal) }, 0);
    }

    fn wait(&mut self) -> Change {
        let mut status = 0;
        wait_until("the job changes", || {
            let flags = libc::WUNTRACED | libc::WNOHANG;
            // SAFETY: the pointer is valid.
            let process = unsafe { libc::waitpid(self.group, &mut status, flags) };
            assert_ne!(process, -1);
            process != 0
        });
        let change = if libc::WIFSTOPPED(status) {
            return Change::Stopped(libc::WSTOPSIG(status));
        } else if libc::WIFEXITED(status) {
            Change::Exited(libc::WEXITSTATUS(status))
        } else {
            Change::Killed(libc::WTERMSIG(status))
        };
        self.has_ended = true;
        change
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if !self.has_ended {
            // SAFETY: the call has no memory operand.
            unsafe { libc::kill(-self.group, libc::SIGKILL) };
        }
    }
}

mod scenario {
    use super::*;

    pub fn leaving_restores_the_terminal(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.expect("size 50 200");
        shell.type_keys(b"\x03\x1a\r");
        for key in [3, 0x1A, b'\r'] {
            job.expect(&format!("key {key}"));
        }
        assert_eq!(shell.count(RESET_END), 0);
        shell.type_keys(b"\x1dq");
        assert_eq!(job.wait(), Change::Exited(0));
        shell.assert_restored();
        shell.wait_for_reset(1);
    }

    pub fn signals_restore_the_terminal(shell: Shell) {
        shell.show();
        let signals = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];
        for (i, signal) in signals.into_iter().enumerate() {
            let mut job = shell.start_until_open();
            job.signal(signal);
            assert_eq!(job.wait(), Change::Exited(128 + signal));
            shell.assert_restored();
            shell.wait_for_reset(i + 1);
        }
        // As with `nohup`. It would see the first one first.
        let mut job = shell.start_with(&Options {
            ignores_hangup: true,
            ..Options::default()
        });
        job.expect("open");
        job.signal(libc::SIGHUP);
        job.signal(libc::SIGTERM);
        assert_eq!(job.wait(), Change::Exited(128 + libc::SIGTERM));
        shell.assert_restored();
    }

    pub fn a_panic_restores_the_terminal_before_its_message(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.expect("size 50 200");
        shell.type_keys(b"p");
        job.expect("report of a panic, raw: false");
        // The code of the test program.
        assert_eq!(job.wait(), Change::Exited(101));
        shell.assert_restored();
        shell.wait_for_reset(1);
    }

    pub fn a_stopped_job_leaves_the_terminal_to_the_shell(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.expect("size 50 200");
        shell.type_keys(b"a");
        job.expect("written");
        // Other keys and settings of the guest.
        shell.type_keys(b"k");
        job.expect("written");
        for round in 1..=2 {
            job.signal(libc::SIGTSTP);
            assert_eq!(job.wait(), Change::Stopped(libc::SIGTSTP));
            shell.assert_restored();
            shell.wait_for_reset(round);
            assert_eq!(shell.count(b"\x1b[?1049l"), round);

            // `bg` stops it again, and it does not change what the shell uses.
            let prompt = shell.show_prompt();
            job.signal(libc::SIGCONT);
            assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
            assert!(is_equal(&settings(&shell.tty), &prompt));

            // `fg`.
            change(&shell.tty, &shell.before);
            shell.give_terminal_to(job.group);
            job.signal(libc::SIGCONT);
            wait_until("raw again", || is_raw(&settings(&shell.tty)));
            wait_until("the other screen is shown again", || {
                shell.count(b"\x1b[?1049h") == 1 + round
            });
            wait_until("the keys are as before", || {
                shell.count(b"\x1b[?1h\x1b=\x1b[?2004h") == 1 + round
            });
        }
        shell.type_keys(b"\x1dq");
        assert_eq!(job.wait(), Change::Exited(0));
        shell.assert_restored();
        shell.wait_for_reset(3);
        assert_eq!(shell.count(b"\x1b[?1049l"), 3);
    }

    /// The shell can have changed the screen, so it does not matter that the guest has not.
    pub fn after_a_stop_the_firmware_restarts_the_screen_again(shell: Shell) {
        shell.show();
        // Only the first one lets the process prepare the terminal for the shell.
        for signal in [libc::SIGTSTP, libc::SIGSTOP] {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            shell.type_keys(b"r");
            job.expect("written");
            shell.type_keys(b"r");
            job.expect("nothing to write");
            job.signal(signal);
            assert_eq!(job.wait(), Change::Stopped(signal));
            shell.take_terminal();
            change(&shell.tty, &shell.before);
            shell.give_terminal_to(job.group);
            job.signal(libc::SIGCONT);
            wait_until("raw again", || is_raw(&settings(&shell.tty)));
            shell.type_keys(b"r");
            job.expect("written");
            shell.type_keys(b"\x1dq");
            assert_eq!(job.wait(), Change::Exited(0));
        }
    }

    pub fn a_job_that_was_stopped_at_once_takes_the_terminal_again(shell: Shell) {
        shell.show();
        // Some shells repair the terminal, and others do not.
        for repairs in [true, false] {
            let mut job = shell.start_until_open();
            job.signal(libc::SIGSTOP);
            assert_eq!(job.wait(), Change::Stopped(libc::SIGSTOP));
            shell.take_terminal();
            if repairs {
                change(&shell.tty, &shell.before);
            }
            shell.give_terminal_to(job.group);
            job.signal(libc::SIGCONT);
            wait_until("raw again", || is_raw(&settings(&shell.tty)));
            shell.type_keys(b"\x1dq");
            assert_eq!(job.wait(), Change::Exited(0));
            shell.assert_restored();
        }
    }

    pub fn a_stopped_job_can_be_ended_in_the_background(shell: Shell) {
        shell.show();
        for continues_first in [false, true] {
            let mut job = shell.start_until_open();
            job.signal(libc::SIGTSTP);
            assert_eq!(job.wait(), Change::Stopped(libc::SIGTSTP));
            let prompt = shell.show_prompt();
            if continues_first {
                job.signal(libc::SIGCONT);
                assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
            }
            // `kill %1` of a shell sends both.
            job.signal(libc::SIGTERM);
            job.signal(libc::SIGCONT);
            assert_eq!(job.wait(), Change::Exited(128 + libc::SIGTERM));
            assert!(is_equal(&settings(&shell.tty), &prompt));
            change(&shell.tty, &shell.before);
        }
        // Also before it had the terminal.
        let mut job = shell.start_with(&Options {
            is_background: true,
            ..Options::default()
        });
        assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
        job.signal(libc::SIGTERM);
        job.signal(libc::SIGCONT);
        job.expect("ended by signal 15");
        assert_eq!(job.wait(), Change::Exited(128 + libc::SIGTERM));
        shell.assert_restored();
    }

    pub fn a_job_that_starts_in_the_background_waits_for_the_foreground(shell: Shell) {
        shell.show();
        let prompt = shell.show_prompt();
        let mut job = shell.start_with(&Options {
            is_background: true,
            ..Options::default()
        });
        for _ in 0..2 {
            assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
            assert!(job.lines.try_recv().is_err());
            assert!(is_equal(&settings(&shell.tty), &prompt));
            job.signal(libc::SIGCONT);
        }
        assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
        change(&shell.tty, &shell.before);
        shell.give_terminal_to(job.group);
        job.signal(libc::SIGCONT);
        job.expect("open");
        assert!(is_raw(&settings(&shell.tty)));
        shell.type_keys(b"\x1dq");
        assert_eq!(job.wait(), Change::Exited(0));
        // Not what the shell had while the job started.
        shell.assert_restored();
    }

    pub fn a_job_that_ends_in_the_background_changes_nothing(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.signal(libc::SIGSTOP);
        assert_eq!(job.wait(), Change::Stopped(libc::SIGSTOP));
        let prompt = shell.show_prompt();
        job.signal(libc::SIGTERM);
        job.signal(libc::SIGCONT);
        assert_eq!(job.wait(), Change::Exited(128 + libc::SIGTERM));
        assert!(is_equal(&settings(&shell.tty), &prompt));
        // This comes after everything that the job has written.
        (&shell.tty).write_all(b"prompt").unwrap();
        wait_until("the prompt", || shell.count(b"prompt") == 1);
        assert_eq!(shell.count(RESET_END), 0);
    }

    pub fn a_job_that_no_shell_controls_is_not_stopped(shell: Shell) {
        shell.show();
        let orphan = |is_background| Options {
            is_background,
            is_orphan: true,
            ..Options::default()
        };
        let mut job = shell.start_with(&orphan(false));
        assert_eq!(job.wait(), Change::Exited(0), "only its parent");
        job.has_ended = false;
        job.expect("open");
        job.expect("size 50 200");
        job.signal(libc::SIGTSTP);
        shell.wait_for_reset(1);
        wait_until("raw again", || is_raw(&settings(&shell.tty)));
        shell.type_keys(b"\x1dq");
        job.expect("done");
        shell.assert_restored();

        shell.take_terminal();
        let mut job = shell.start_with(&orphan(true));
        assert_eq!(job.wait(), Change::Exited(0), "only its parent");
        job.has_ended = false;
        let line = "cannot use the terminal: the process is in the background, and no shell \
                    controls it";
        job.expect(line);
        shell.assert_restored();
    }

    pub fn a_job_stops_although_the_shell_ignores_that_signal(shell: Shell) {
        shell.show();
        let prompt = shell.show_prompt();
        let mut job = shell.start_with(&Options {
            is_background: true,
            ignores_background: true,
            ..Options::default()
        });
        assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
        assert!(is_equal(&settings(&shell.tty), &prompt));
    }

    pub fn a_stop_in_the_middle_of_a_sequence_does_not_leave_its_rest(shell: Shell) {
        for_every_cut(&shell, libc::SIGTSTP);
    }

    pub fn a_pause_in_the_middle_of_a_sequence_does_not_leave_its_rest(shell: Shell) {
        // As above, but the job cannot do anything before it stops.
        for_every_cut(&shell, libc::SIGSTOP);
    }

    /// Stops a job while the terminal has only a part of its output, and compares everything that the
    /// terminal gets. This is repeated until that part has ended at every byte of [`FILLING`].
    fn for_every_cut(shell: &Shell, signal: libc::c_int) {
        const UNIT: usize = FILLING.len();
        let mut seen = [false; UNIT];
        let mut shift = Shift::default();
        // The first one always shows how much the terminal takes.
        let mut signals = iter::once(libc::SIGTSTP).chain(iter::repeat(signal));
        let mut taken = 0;
        let mut wanted = None;
        for _ in 0..200 {
            let signal = signals.next().unwrap();
            let mut job = shell.start_with(&Options {
                shift,
                ..Options::default()
            });
            job.expect("open");
            job.expect("size 50 200");
            // Nobody shows it, so the terminal only takes a part.
            shell.type_keys(b"f");
            job.expect("full");
            job.signal(signal);
            assert_eq!(job.wait(), Change::Stopped(signal));
            let was_restored = signal == libc::SIGTSTP;
            if was_restored {
                shell.assert_restored();
                shell.give_terminal_to(job.group);
            }
            job.signal(libc::SIGCONT);
            // With the settings of the shell, the terminal would show the key.
            wait_until("raw again", || is_raw(&settings(&shell.tty)));
            shell.type_keys(b"e");
            let shown = shell.show_until(FILLING_END);
            let units = job.lines.recv_timeout(TIMEOUT).unwrap();
            let units = units.strip_prefix("units ").unwrap().parse().unwrap();
            let cut = check_continued(&shown, units, shift, was_restored);
            shell.type_keys(b"\x1dq");
            assert_eq!(job.wait(), Change::Exited(0));
            shell.assert_restored();
            shell.drop_output();

            let place = match cut {
                Some(cut) => {
                    taken = cut - FILLING_START.len();
                    let is_after = taken >= shift.unit * UNIT + shift.count;
                    (taken - if is_after { shift.count } else { 0 }) % UNIT
                }
                // It was in front of the sequence or of the character. Nothing shows which one.
                None => match wanted {
                    Some(place @ (0 | CHARACTER)) => place,
                    _ => continue,
                },
            };
            if signal == signals.clone().next().unwrap() {
                seen[place] = true;
            }
            let Some(next) = seen.iter().position(|seen| !seen) else {
                return;
            };
            // The terminal takes the same length the next time, so more characters shortly before the
            // end of that move the end. If it takes another length, there are more rounds.
            wanted = Some(next);
            shift = Shift {
                unit: taken / UNIT - 10,
                count: (taken - next) % UNIT,
            };
        }
        panic!("not every place was tested: {seen:?}");
    }

    /// Checks what the terminal has got from a job that has filled it, was stopped and has continued.
    /// Returns how much it had got before the stop. `None` if that ended between two characters or
    /// sequences, and the output does not show where.
    fn check_continued(
        shown: &[u8],
        units: usize,
        shift: Shift,
        was_restored: bool,
    ) -> Option<usize> {
        const CAN: u8 = 0x18;
        // The test program writes a line before.
        let mut start = shown.windows(FILLING_START.len());
        let start = start.position(|w| w == FILLING_START);
        let shown = &shown[start.unwrap_or_else(|| panic!("{}", shown.escape_ascii()))..];
        let mut output = FILLING_START.to_vec();
        // The places where a character or a sequence starts.
        let mut starts = vec![0];
        for unit in 0..units {
            if unit == shift.unit {
                starts.extend(output.len()..output.len() + shift.count);
                output.extend(vec![b'x'; shift.count]);
            }
            starts.extend([output.len(), output.len() + CHARACTER]);
            output.extend(FILLING);
        }
        starts.push(output.len());
        output.extend(FILLING_END);

        let is_can = |b: &u8| *b == CAN;
        let Some(cut) = shown.iter().position(is_can) else {
            assert!(!was_restored);
            assert_same(shown, &output);
            return None;
        };
        assert_same(&shown[..cut], &output[..cut]);
        let last = shown.iter().rposition(is_can).unwrap();
        // The terminal can have taken a part of what restores it.
        let reset = b"\x18\x1b7\x1b[r\x1b8\x0f\x1b(B\x1b)B\x1b[0m\x1b[4l\x1b[?7h\x1b[?25h\x1b[?1l\x1b[?2004l\x1b>\r\r\n";
        let part = &shown[cut..last];
        assert!(reset.starts_with(part), "{}", part.escape_ascii());
        assert!(was_restored || part.is_empty());
        // Then the states of the terminal again, and what it had not taken completely.
        let mut rest = match was_restored {
            true => b"\x18\x0f\x1b(B\x1b)B\x1b[?1h".to_vec(),
            false => vec![CAN],
        };
        let whole = starts.iter().rfind(|&&start| start <= cut).unwrap();
        assert!(was_restored || *whole < cut, "nothing had to be canceled");
        rest.extend(&output[*whole..]);
        assert_same(&shown[last..], &rest);
        Some(cut)
    }

    /// Shows only the place of a difference, because the output is long.
    fn assert_same(shown: &[u8], expected: &[u8]) {
        let same = shown.iter().zip(expected).take_while(|(a, b)| a == b);
        let same = same.count();
        let near = |data: &[u8]| {
            let part = &data[same.saturating_sub(40)..data.len().min(same + 80)];
            part.escape_ascii().to_string()
        };
        assert!(
            shown == expected,
            "different after {same} bytes, of {} and {}:\n{}\ninstead of\n{}",
            shown.len(),
            expected.len(),
            near(shown),
            near(expected)
        );
    }

    pub fn a_job_in_the_background_does_not_use_the_terminal(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.expect("size 50 200");
        shell.type_keys(b"w");
        job.expect("waiting for the background");
        let prompt = shell.show_prompt();
        // Without looking at the signals, which would stop it before.
        job.expect("nothing read or written");
        assert_eq!(job.wait(), Change::Stopped(libc::SIGTTOU));
        job.signal(libc::SIGTERM);
        job.signal(libc::SIGCONT);
        assert_eq!(job.wait(), Change::Exited(128 + libc::SIGTERM));
        assert!(is_equal(&settings(&shell.tty), &prompt));
    }

    pub fn a_pasted_text_does_not_reach_the_shell(shell: Shell) {
        shell.show();
        let mut paste = b"\x1dq".to_vec();
        // Much more than the terminal can keep, so dropping only what it has is not enough.
        paste.extend(b"echo command\r".repeat(16_000));
        // On a busy host, there can be gaps. Then the rest does reach the shell.
        for round in 1.. {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            let mut window = shell.window.as_ref().unwrap().try_clone().unwrap();
            let paste = paste.clone();
            let (has_ended, end) = mpsc::channel();
            let writer = thread::spawn(move || {
                for part in paste.chunks(1000) {
                    window.write_all(part).unwrap();
                }
                end.recv().unwrap();
                window.write_all(b"\rend\r").unwrap();
            });
            assert_eq!(job.wait(), Change::Exited(0));
            shell.assert_restored();
            shell.take_terminal();
            has_ended.send(()).unwrap();
            let mut lines = BufReader::new(shell.tty.try_clone().unwrap()).lines();
            let mut commands = 0;
            while let line = lines.next().unwrap().unwrap()
                && line != "end"
            {
                commands += usize::from(line.contains("command"));
            }
            writer.join().unwrap();
            if commands == 0 {
                return;
            }
            assert!(round < 50, "{commands} commands");
        }
    }

    pub fn closing_the_window_ends_the_job(mut shell: Shell) {
        // Without somebody who shows it, because that would keep the window open.
        for ignores_hangup in [false, true] {
            let mut job = shell.start_with(&Options {
                ignores_hangup,
                ..Options::default()
            });
            job.expect("open");
            job.expect("size 50 200");
            shell.window = None;
            let change = job.wait();
            // It can notice either of them first.
            let is_signal = change == Change::Exited(128 + libc::SIGHUP) && !ignores_hangup;
            assert!(is_signal || change == Change::Exited(1), "{change:?}");
            // The process of the shell has no terminal now.
            shell = Shell::new();
        }
    }

    pub fn a_killed_job_can_be_repaired_with_the_documented_command(shell: Shell) {
        shell.show();
        let mut job = shell.start_until_open();
        job.signal(libc::SIGKILL);
        assert_eq!(job.wait(), Change::Killed(libc::SIGKILL));
        assert!(is_raw(&settings(&shell.tty)));
        shell.take_terminal();
        let terminal = || Stdio::from(shell.tty.try_clone().unwrap());
        let mut sh = Command::new("/bin/sh");
        sh.stdin(terminal()).stdout(terminal()).stderr(terminal());
        let mut sh = sh.spawn().unwrap();
        // Ctrl+J, because Enter does not end the line.
        shell.type_keys(b"stty sane\nexit 7\n");
        let mut status = None;
        wait_until("the shell ends", || {
            status = sh.try_wait().unwrap();
            status.is_some()
        });
        assert_eq!(status.unwrap().code(), Some(7));
        let after = settings(&shell.tty);
        let line = libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN;
        assert_eq!(after.c_lflag & line, line);
        assert_ne!(after.c_iflag & libc::ICRNL, 0);
        assert_ne!(after.c_oflag & libc::OPOST, 0);
    }

    pub fn a_terminal_that_takes_nothing_is_restored(shell: Shell) {
        // Nobody reads what the window should show.
        for ending in [&b"\x1dq"[..], b""] {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            shell.type_keys(b"f");
            job.expect("full");
            let code = match ending {
                b"" => {
                    job.signal(libc::SIGTERM);
                    128 + libc::SIGTERM
                }
                _ => {
                    shell.type_keys(ending);
                    0
                }
            };
            assert_eq!(job.wait(), Change::Exited(code));
            shell.assert_restored();
            // For the next one.
            shell.drop_output();
        }
    }

    pub fn unread_input_does_not_reach_the_shell(shell: Shell) {
        shell.show();
        for keys in [&b"\x1dq"[..], b"d"] {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            // The job reads single bytes.
            let mut input = keys.to_vec();
            input.extend(b"echo command\recho command\r\n".repeat(20));
            shell.type_keys(&input);
            assert_eq!(job.wait(), Change::Exited(0));
            shell.assert_restored();
            assert_eq!(shell.unread(), 0);
        }
    }

    /// Only the lower limits. The job may take longer, but never less.
    pub fn the_end_waits_for_a_gap_in_the_input(shell: Shell) {
        shell.show();
        let end = Duration::from_millis(50);
        for (keys, gap) in [
            (&b"\x1dq"[..], end),
            // This is `discard_input` before the same end.
            (b"d", Duration::from_millis(200) + end),
        ] {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            let start = Instant::now();
            shell.type_keys(keys);
            assert_eq!(job.wait(), Change::Exited(0));
            let time = start.elapsed();
            assert!(time >= gap, "{time:?}, not {gap:?}");
        }
    }

    /// While the job waits for a terminal that takes nothing, its settings are already as before.
    ///
    /// What comes between the last read and the change of the settings is dropped just after that,
    /// and again here. So no test can tell whether the first of the two is missing.
    pub fn input_during_the_end_does_not_reach_the_shell(shell: Shell) {
        // Nobody reads what the window should show.
        for _ in 0..50 {
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            shell.type_keys(b"f");
            job.expect("full");
            let start = Instant::now();
            shell.type_keys(b"\x1dq");
            wait_until("the settings are as before", || {
                is_equal(&settings(&shell.tty), &shell.before)
            });
            // So that it does not end before the input is there.
            job.signal(libc::SIGSTOP);
            let change = job.wait();
            let is_stopped = change == Change::Stopped(libc::SIGSTOP);
            // The job waits for the terminal for a second, and drops the input only after that. On
            // a busy host, it can be stopped later, or end first.
            if is_stopped && start.elapsed() < Duration::from_secs(1) {
                assert_eq!(shell.unread(), 0);
                shell.type_keys(b"echo command\r");
                wait_until("the input is there", || shell.unread() > 0);
                job.signal(libc::SIGCONT);
                assert_eq!(job.wait(), Change::Exited(0));
                shell.assert_restored();
                assert_eq!(shell.unread(), 0);
                return;
            }
            if is_stopped {
                job.signal(libc::SIGCONT);
                assert_eq!(job.wait(), Change::Exited(0));
            } else {
                assert_eq!(change, Change::Exited(0));
            }
            shell.drop_output();
        }
        panic!("the job was never stopped in time");
    }

    pub fn the_other_screen_is_left_only_if_it_is_shown(shell: Shell) {
        shell.show();
        let leaves = b"\x1b[?1049l";
        let mut resets = 0;
        let mut run = |keys: &[u8], reports: usize| {
            let before = shell.count(leaves);
            let mut job = shell.start_until_open();
            job.expect("size 50 200");
            for key in &keys[..reports] {
                shell.type_keys(&[*key]);
                job.expect("written");
            }
            shell.type_keys(&keys[reports..]);
            assert_eq!(job.wait(), Change::Exited(0));
            resets += 1;
            shell.wait_for_reset(resets);
            shell.count(leaves) - before
        };
        assert_eq!(run(b"\x1dq", 0), 0);
        assert_eq!(run(b"a\x1dq", 1), 1);
        // The guest itself has left it.
        assert_eq!(run(b"ab\x1dq", 2), 1);
        // It has too, but the terminal never got that.
        assert_eq!(run(b"ax", 1), 1);
    }

    pub fn only_a_terminal_can_be_used(shell: Shell) {
        shell.show();
        for (options, message) in [
            (
                Options {
                    has_no_input: true,
                    ..Options::default()
                },
                "the standard input and output must be a terminal",
            ),
            (
                Options {
                    has_own_session: true,
                    ..Options::default()
                },
                "cannot open the terminal of this process: No such device or address (os error 6)",
            ),
        ] {
            let mut job = shell.start_with(&options);
            job.expect(message);
            job.expect("hint: ssh only creates one for a command with -t");
            assert_eq!(job.wait(), Change::Exited(1));
            shell.assert_restored();
        }
        assert_eq!(shell.count(RESET_END), 0);
    }
}

/// What comes before [`FILLING`].
const FILLING_START: &[u8] = b"\x1b[?1h";
/// What fills the terminal. Mostly, it takes only a part of one of these units at the end.
const FILLING: &[u8] = b"\x1b[1;31m\xc3\xa9";
/// Where its character starts, after the sequence.
const CHARACTER: usize = FILLING.len() - "é".len();
const FILLING_END: &[u8] = b"end";

/// Whether SIGTERM would end the process now, if it came to this thread.
fn is_termination_blocked() -> bool {
    // SAFETY: the pointers are valid or may be null, and an all-zero set is valid.
    unsafe {
        let mut set = zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut set);
        libc::sigismember(&set, libc::SIGTERM) == 1
    }
}

/// The process of a job. It reports what it does as lines of the standard error.
#[test]
#[ignore = "only for the other tests"]
fn job_process() {
    // SAFETY: the pointers are valid or may be null, and the set is initialized before it is used.
    unsafe {
        let mut set = zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, ptr::null_mut());
    }
    panic::set_hook(Box::new(|_| {
        let tty = File::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
        eprintln!("report of a panic, raw: {}", is_raw(&settings(&tty)));
    }));
    let terminal = match Terminal::open(Charset::Utf8) {
        Ok(terminal) => terminal,
        Err(error) => {
            eprintln!("{error}");
            exit(match error {
                TerminalError::Signal(signal) => 128 + signal,
                _ => 1,
            });
        }
    };
    assert!(is_termination_blocked());
    eprintln!("open");
    let size = terminal.size().unwrap();
    eprintln!("size {} {}", size.rows, size.columns);
    let code = use_terminal(terminal);
    assert!(!is_termination_blocked());
    eprintln!("done");
    exit(code);
}

fn use_terminal(mut terminal: Terminal) -> libc::c_int {
    let mut keys = Keys::new();
    let mut units = 0;
    loop {
        let file = |fd, events| libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let output = if terminal.has_output() {
            libc::POLLOUT
        } else {
            0
        };
        let mut files = [
            file(terminal.signals().as_raw_fd(), libc::POLLIN),
            file(terminal.as_fd().as_raw_fd(), libc::POLLIN | output),
        ];
        let timeout = keys.timeout(Instant::now()).map_or(-1, |timeout| {
            libc::c_int::try_from(timeout.as_micros().div_ceil(1000)).unwrap()
        });
        // SAFETY: the pointer is valid for this number of entries.
        unsafe { libc::poll(files.as_mut_ptr(), files.len() as libc::nfds_t, timeout) };
        let mut key = [0];
        // Before the read, as `Keys` wants it.
        let empty_at = Instant::now();
        let result = match terminal.handle_signals() {
            Ok(Some(signal)) => return 128 + signal,
            Ok(None) => terminal.write().and_then(|()| terminal.read(&mut key)),
            Err(error) => Err(error),
        };
        match result {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return 1,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                keys.handle_timeout(empty_at);
                continue;
            }
            Err(error) => panic!("{error}"),
        }
        let mut guest = Vec::new();
        if keys.read(&key, Instant::now(), &mut guest).leave {
            return 0;
        }
        match guest[..] {
            [] => {}
            [b'p'] => panic!("expected"),
            [b'd'] => {
                terminal.discard_input();
                return 0;
            }
            // To the other screen, and back.
            [b'a'] => show(&mut terminal, b"\x1b[?1049h"),
            [b'b'] => show(&mut terminal, b"\x1b[?1049l"),
            // The start of the firmware.
            [b'r'] => {
                terminal.show(b"\x1b[=3h");
                match terminal.has_output() {
                    true => show(&mut terminal, b""),
                    false => eprintln!("nothing to write"),
                }
            }
            [b'k'] => show(&mut terminal, b"\x1b[?1h\x1b=\x1b[?2004h"),
            [b'w'] => {
                eprintln!("waiting for the background");
                // SAFETY: the calls have no memory operand.
                wait_until("in the background", || unsafe {
                    libc::tcgetpgrp(0) != libc::getpgrp()
                });
                let error = terminal.read(&mut key).unwrap_err();
                assert_eq!(error.kind(), ErrorKind::WouldBlock);
                terminal.show(b"text");
                terminal.write().unwrap();
                assert!(terminal.has_output());
                eprintln!("nothing read or written");
            }
            [b'x'] => {
                terminal.show(b"\x1b[?1049l");
                return 0;
            }
            [b'f'] => {
                let shift = env::var(SHIFT).unwrap();
                let (unit, count) = shift.split_once(' ').unwrap();
                let (unit, count): (usize, usize) = (unit.parse().unwrap(), count.parse().unwrap());
                terminal.show(FILLING_START);
                while !terminal.is_full() {
                    for _ in 0..100 {
                        if units == unit {
                            terminal.show(&vec![b'x'; count]);
                        }
                        terminal.show(FILLING);
                        units += 1;
                    }
                    terminal.write().unwrap();
                }
                assert!(terminal.has_output());
                eprintln!("full");
            }
            // The end of that.
            [b'e'] => {
                terminal.show(FILLING_END);
                eprintln!("units {units}");
            }
            [other, ..] => eprintln!("key {other}"),
        }
    }
}

fn show(terminal: &mut Terminal, data: &[u8]) {
    terminal.show(data);
    assert!(terminal.has_output());
    terminal.write().unwrap();
    assert!(!terminal.has_output());
    eprintln!("written");
}
