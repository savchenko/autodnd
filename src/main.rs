mod capture;
mod events;
mod state;
mod unix;

use capture::{read_snapshot, Snapshot};
use events::Tracker;
use state::State;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{ChildStdout, Command, ExitCode};
use std::time::{Duration, Instant};
use unix::{log, readable, wait, ManagedChild, PipeChild, Shutdown, TimedOutput};

const COALESCE: Duration = Duration::from_millis(150);
const RESTART: Duration = Duration::from_secs(2);
const USAGE: &str = "usage: autodnd --on <command> --off <command>";
const HELP: &str = "\
usage: autodnd --on <command> --off <command>

Watch PipeWire for captures and run shell commands on transitions

Options:
  --on <command>   Run after 2s of continuous capture
  --off <command>  Run after 5s of stopped capture
  -h, --help       Show this help
  -V, --version    Show version";

#[derive(Debug, PartialEq, Eq)]
struct Commands {
    on: OsString,
    off: OsString,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Run(Commands),
    Help,
    Version,
}

fn set_command(slot: &mut Option<OsString>, flag: &str, value: OsString) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {flag} option"));
    }
    if value.is_empty() {
        return Err(format!("{flag} command cannot be empty"));
    }
    *slot = Some(value);
    Ok(())
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Action, String> {
    let mut iter = args.into_iter();
    let _program = iter.next();
    let mut on = None;
    let mut off = None;

    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            return Ok(Action::Help);
        }
        if arg == "-V" || arg == "--version" {
            return Ok(Action::Version);
        }
        if arg == "--on" {
            let value = iter.next().ok_or("--on requires a command")?;
            set_command(&mut on, "--on", value)?;
        } else if arg == "--off" {
            let value = iter.next().ok_or("--off requires a command")?;
            set_command(&mut off, "--off", value)?;
        } else if let Some(value) = arg.as_bytes().strip_prefix(b"--on=") {
            set_command(&mut on, "--on", OsStr::from_bytes(value).to_os_string())?;
        } else if let Some(value) = arg.as_bytes().strip_prefix(b"--off=") {
            set_command(&mut off, "--off", OsStr::from_bytes(value).to_os_string())?;
        } else {
            return Err(format!("unexpected argument: {}", arg.to_string_lossy()));
        }
    }

    match (on, off) {
        (Some(on), Some(off)) => Ok(Action::Run(Commands { on, off })),
        (None, None) => Err("missing --on and --off commands".into()),
        (None, Some(_)) => Err("missing --on command".into()),
        (Some(_), None) => Err("missing --off command".into()),
    }
}

fn snapshot(stop: &Shutdown) -> io::Result<Snapshot> {
    let end = Instant::now() + Duration::from_secs(5);
    let mut child = PipeChild::start("pw-dump", &["-N"])?;
    let output = TimedOutput {
        output: &mut child.stdout,
        stop,
        end,
    };
    let graph = read_snapshot(BufReader::new(output))?;
    // stdout may close before the process exits.
    let status = child.process.wait(stop, Some(end))?;
    if !status.success() {
        return Err(io::Error::other(status.to_string()));
    }
    Ok(graph)
}

// A pipe read can split anywhere, including inside a UTF-8 character.
#[derive(Default)]
struct Lines(Vec<u8>);

impl Lines {
    fn feed(&mut self, bytes: &[u8], mut classify: impl FnMut(&str) -> bool) -> bool {
        let mut relevant = false;
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            if let Some(line) = part.strip_suffix(b"\n") {
                self.0.extend_from_slice(line);
                relevant |= classify(&String::from_utf8_lossy(&self.0));
                self.0.clear();
            } else {
                self.0.extend_from_slice(part);
            }
        }
        relevant
    }

    fn drain(
        &mut self,
        pipe: &mut ChildStdout,
        stop: &Shutdown,
        mut classify: impl FnMut(&str) -> bool,
    ) -> io::Result<(bool, bool)> {
        let mut buf = [0u8; 8192];
        let mut relevant = false;
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => return Ok((false, relevant)),
                Ok(n) => relevant |= self.feed(&buf[..n], &mut classify),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
                Err(e) => return Err(e),
            }
            let mut fds = [stop.fd(), readable(pipe.as_raw_fd())];
            wait(&mut fds, Some(Instant::now()))?;
            if fds[1].revents == 0 {
                return Ok((true, relevant));
            }
        }
    }
}

fn watch(state: &mut State, commands: &Commands, stop: &Shutdown) -> io::Result<()> {
    let mut pw = PipeChild::start("pw-mon", &["-N", "-o", "-a", "-p"])?;
    let mut pa = PipeChild::start("pactl", &["subscribe"])?;
    let mut tracker = Tracker::default();
    let mut pw_lines = Lines::default();
    let mut pa_lines = Lines::default();
    let mut refresh = Some(Instant::now());

    loop {
        let deadline = [refresh, state.deadline()].into_iter().flatten().min();
        let mut fds = [
            stop.fd(),
            readable(pw.stdout.as_raw_fd()),
            readable(pa.stdout.as_raw_fd()),
        ];
        wait(&mut fds, deadline)?;
        let now = Instant::now();
        let mut relevant = false;
        if fds[1].revents != 0 {
            let (alive, hit) = pw_lines.drain(&mut pw.stdout, stop, |line| tracker.line(line))?;
            if !alive {
                return Ok(());
            }
            relevant |= hit;
        }
        if fds[2].revents != 0 {
            let (alive, hit) = pa_lines.drain(&mut pa.stdout, stop, |line| {
                line.contains(" on source-output ")
            })?;
            if !alive {
                return Ok(());
            }
            relevant |= hit;
        }
        if relevant {
            refresh.get_or_insert(now + COALESCE);
        }

        // Reconcile queued changes before committing a transition, even if its
        // timer fires before the coalescing window closes.
        let transition_due = state.deadline().is_some_and(|d| d <= now);
        if refresh.is_some_and(|d| d <= now || transition_due) {
            refresh = None;
            if let Ok(graph) = snapshot(stop) {
                tracker.inert_ids = graph.inert_ids;
                state.observe(now, graph.labels);
            }
            // A stop signal may have interrupted the snapshot.
            wait(&mut [stop.fd()], Some(Instant::now()))?;
            if transition_due {
                // Read any changes that arrived during pw-dump before acting.
                continue;
            }
        }
        if let Some(active) = state.due(now) {
            let (label, cmd) = if active {
                ("on", &commands.on)
            } else {
                ("off", &commands.off)
            };
            let mut controller =
                ManagedChild::spawn(Command::new("sh").arg("-c").arg(cmd)).inspect_err(|_| {
                    // The action was never sent. Reconcile on monitor restart.
                    *state = State::default();
                })?;
            let status = controller.wait(stop, None)?;
            if !status.success() {
                log(&format!("{label} command failed: {status}"));
            }
        }
    }
}

fn run(commands: &Commands) -> io::Result<()> {
    let runtime = ["XDG_RUNTIME_DIR", "TMPDIR", "TEMPDIR", "TEMP"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .find(|p| p.is_dir())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no runtime/temp directory"))?;
    let stop = Shutdown::new()?;
    let _lock = unix::singleton(&runtime, &stop)?;
    unix::start_log();
    log("started");
    let mut state = State::default();
    loop {
        match watch(&mut state, commands, &stop) {
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => return Err(e),
            Err(e) => log(&format!("watch failed: {e}; restarting in 2s")),
            Ok(()) => log("pw-mon or pactl subscribe exited; restarting in 2s"),
        }
        state.reset_timers();
        wait(&mut [stop.fd()], Some(Instant::now() + RESTART))?;
    }
}

fn main() -> ExitCode {
    let commands = match parse_args(env::args_os()) {
        Ok(Action::Run(commands)) => commands,
        Ok(Action::Help) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Ok(Action::Version) => {
            println!("autodnd {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("autodnd: {err}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&commands) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("autodnd: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Action, String> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn fragmented_lines_and_blank_block_terminators() {
        let mut lines = Lines::default();
        let mut received = Vec::new();
        let mut save = |s: &str| {
            received.push(s.to_owned());
            s == "α"
        };
        assert!(!lines.feed(&[0xce], &mut save));
        assert!(lines.feed(&[0xb1, b'\n', b'\n', b'x'], &mut save));
        assert!(!lines.feed(b"yz\n", &mut save));
        assert_eq!(received, ["α", "", "xyz"]);
    }

    #[test]
    fn cli_argument_parsing() {
        assert_eq!(
            parse(&["autodnd", "--on", "cmd on", "--off", "cmd off"]),
            Ok(Action::Run(Commands {
                on: OsString::from("cmd on"),
                off: OsString::from("cmd off"),
            }))
        );
        assert_eq!(
            parse(&["autodnd", "--off=off", "--on=on"]),
            Ok(Action::Run(Commands {
                on: OsString::from("on"),
                off: OsString::from("off"),
            }))
        );
        assert_eq!(parse(&["autodnd", "--help"]), Ok(Action::Help));
        assert_eq!(parse(&["autodnd", "-h"]), Ok(Action::Help));
        assert_eq!(parse(&["autodnd", "--version"]), Ok(Action::Version));
        assert_eq!(parse(&["autodnd", "-V"]), Ok(Action::Version));

        for invalid in [
            &["autodnd"][..],
            &["autodnd", "--on", "a"][..],
            &["autodnd", "--off", "b"][..],
            &["autodnd", "--on"][..],
            &["autodnd", "--off"][..],
            &["autodnd", "--on", "", "--off", "b"][..],
            &["autodnd", "--on=a", "--off="][..],
            &["autodnd", "--on", "a", "--on", "b", "--off", "c"][..],
            &["autodnd", "--on", "a", "--off", "b", "extra"][..],
        ] {
            assert!(parse(invalid).is_err(), "expected error for {invalid:?}");
        }
    }
}
