//! Bound the duration of power queries and writes. In particular, the root
//! helper must get back to its disconnect recovery loop when a write stalls.
use std::io::{self, Read};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub fn output(args: &[&str]) -> io::Result<Output> {
    run(Command::new("/usr/bin/pmset").args(args), Duration::from_millis(1500))
}

fn read_pipe(mut pipe: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn run(command: &mut Command, timeout: Duration) -> io::Result<Output> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let out = child.stdout.take().expect("piped stdout");
    let err = child.stderr.take().expect("piped stderr");
    std::thread::scope(|scope| {
        // Drain both pipes while waiting, including large lists of assertions.
        let stdout = scope.spawn(|| read_pipe(out));
        let stderr = scope.spawn(|| read_pipe(err));
        let deadline = Instant::now() + timeout;
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                Ok(None) => break Err(io::Error::new(io::ErrorKind::TimedOut, "pmset 执行超时")),
                Err(e) => break Err(e),
            }
        };
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        Ok(Output {
            status: result?,
            stdout: stdout.join().expect("stdout reader")?,
            stderr: stderr.join().expect("stderr reader")?,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hung_command_is_terminated_and_output_is_collected() {
        let output = run(Command::new("/bin/echo").arg("ok"), Duration::from_secs(1)).unwrap();
        assert_eq!(output.stdout, b"ok\n");
        let error = run(Command::new("/bin/sleep").arg("30"), Duration::from_millis(20)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
