//! Runs shell commands for the tools that need one.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use nca_common::tool::ToolResult;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Bytes kept from the start of each output stream. Output past the head and tail is dropped as
/// it arrives, so a command that prints without end cannot exhaust memory.
const HEAD_BYTES: usize = 1024 * 1024;
/// Bytes kept from the end of each output stream.
const TAIL_BYTES: usize = 1024 * 1024;
/// Longest command output, in characters, that reaches the model. It stays in the conversation,
/// so every later request pays for it again.
const MAX_MODEL_CHARS: usize = 8_000;
const SAVED_OUTPUT_PREFIX: &str = "nca-output-";
const SAVED_OUTPUT_SUFFIX: &str = ".log";
/// How long a saved output is kept. Saving the next one removes those that are older.
const SAVED_OUTPUT_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// How long to keep reading once the shell has exited. A command it left in the background keeps
/// the output open, and waiting for it would hold the tool until its timeout.
const BACKGROUND_GRACE: Duration = Duration::from_millis(250);

/// What a finished or stopped command produced.
#[derive(Debug)]
pub struct ShellOutput {
    /// Standard output followed by standard error.
    pub text: String,
    /// `None` when a signal ended the command.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
}

/// Run `command` with `sh` in `cwd`.
///
/// The command gets its own process group, or a job object on Windows. A timeout, or dropping the
/// returned future, kills the whole group, so a cancelled build does not keep running.
pub async fn run(command: &str, cwd: &Path, limit: Duration) -> std::io::Result<ShellOutput> {
    let mut shell = tokio::process::Command::new("sh");
    shell
        .arg("-lc")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    shell.process_group(0);
    // `Group::new` resumes it, once it is in the job that its children have to inherit.
    #[cfg(windows)]
    shell.creation_flags(windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
    let mut child = shell.spawn()?;
    let group = ProcessGroup::track(&child)?;

    let mut stdout = Capture::default();
    let mut stderr = Capture::default();
    let mut background = false;
    let finished = {
        let (out_pipe, err_pipe) = (child.stdout.take(), child.stderr.take());
        let read = async {
            tokio::join!(stdout.read(out_pipe), stderr.read(err_pipe));
        };
        tokio::pin!(read);
        let mut reading = true;
        let wait = async {
            let status = loop {
                tokio::select! {
                    status = child.wait() => break status,
                    () = &mut read, if reading => reading = false,
                }
            };
            if reading {
                background = tokio::time::timeout(BACKGROUND_GRACE, &mut read)
                    .await
                    .is_err();
            }
            status
        };
        tokio::time::timeout(limit, wait).await
    };

    let mut text = stdout.into_text();
    let errors = stderr.into_text();
    if !text.is_empty() && !errors.is_empty() {
        text.push('\n');
    }
    text.push_str(&errors);

    let Ok(status) = finished else {
        drop(group);
        return Ok(ShellOutput {
            text,
            exit_code: None,
            timed_out: true,
        });
    };
    group.release();
    if background {
        text.push_str("\n[a background process is still running; its later output is not shown]");
    }
    Ok(ShellOutput {
        text,
        exit_code: status?.code(),
        timed_out: false,
    })
}

/// Run `command` and turn the outcome into a tool result. A failed command keeps its output, and
/// the error says how it ended.
pub async fn run_tool(call_id: &str, command: &str, cwd: &Path, timeout_secs: u64) -> ToolResult {
    let (output, error) = match run(command, cwd, Duration::from_secs(timeout_secs)).await {
        Err(err) => (String::new(), Some(format!("failed to run command: {err}"))),
        Ok(done) if done.timed_out => (
            done.text,
            Some(format!(
                "Command timed out after {timeout_secs}s and was stopped"
            )),
        ),
        Ok(done) => match done.exit_code {
            Some(0) if done.text.is_empty() => ("Command exited with status 0".into(), None),
            Some(0) => (done.text, None),
            Some(code) => (
                done.text,
                Some(format!("Command exited with status {code}")),
            ),
            None => (done.text, Some("Command was stopped by a signal".into())),
        },
    };
    ToolResult {
        call_id: call_id.to_string(),
        success: error.is_none(),
        output: shorten(output).await,
        error,
    }
}

/// Keep both ends of a long output and save what was captured to a file, so the model can search what was
/// cut instead of running a slow build again.
async fn shorten(output: String) -> String {
    if output.chars().count() <= MAX_MODEL_CHARS {
        return output;
    }
    let saved = tokio::task::spawn_blocking({
        let output = output.clone();
        move || save_output(&output)
    })
    .await
    .ok()
    .and_then(Result::ok);
    super::cut_middle(output, MAX_MODEL_CHARS, 50, |omitted| match &saved {
        Some(path) => format!(
            "\n[... {omitted} characters omitted. The captured output is in {}; search that file with rg or sed in a shell command instead of running this again ...]\n",
            path.display()
        ),
        None => format!(
            "\n[... {omitted} characters omitted; filter the output with rg, head, or tail ...]\n"
        ),
    })
}

/// Write `output` to a new file in the system's temporary folder, readable by this user only.
fn save_output(output: &str) -> std::io::Result<std::path::PathBuf> {
    use std::io::Write as _;
    remove_old_outputs(&std::env::temp_dir(), SAVED_OUTPUT_AGE);
    let mut file = tempfile::Builder::new()
        .prefix(SAVED_OUTPUT_PREFIX)
        .suffix(SAVED_OUTPUT_SUFFIX)
        .tempfile()?;
    file.write_all(output.as_bytes())?;
    let (_, path) = file.keep().map_err(|err| err.error)?;
    Ok(path)
}

/// Delete saved outputs in `dir` that were written longer than `age` ago.
fn remove_old_outputs(dir: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let saved = entry.file_type().is_ok_and(|kind| kind.is_file())
            && entry.file_name().to_str().is_some_and(|name| {
                name.starts_with(SAVED_OUTPUT_PREFIX) && name.ends_with(SAVED_OUTPUT_SUFFIX)
            });
        let old = || {
            let written = entry.metadata().and_then(|meta| meta.modified()).ok()?;
            written.elapsed().ok().map(|elapsed| elapsed > age)
        };
        if saved && old() == Some(true) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: usize,
}

impl Capture {
    async fn read(&mut self, pipe: Option<impl AsyncRead + Unpin>) {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut chunk = vec![0; 16 * 1024];
        while let Ok(count) = pipe.read(&mut chunk).await {
            if count == 0 {
                break;
            }
            self.push(&chunk[..count]);
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        let room = HEAD_BYTES.saturating_sub(self.head.len()).min(bytes.len());
        let (head, rest) = bytes.split_at(room);
        self.head.extend_from_slice(head);
        self.tail.extend_from_slice(rest);
        // Trim at twice the limit, so the bytes move once per `TAIL_BYTES` read.
        if self.tail.len() > 2 * TAIL_BYTES {
            self.trim_tail();
        }
    }

    fn trim_tail(&mut self) {
        let excess = self.tail.len().saturating_sub(TAIL_BYTES);
        self.tail.drain(..excess);
        self.dropped += excess;
    }

    fn into_text(mut self) -> String {
        if self.dropped > 0 {
            self.trim_tail();
            let mut text = String::from_utf8_lossy(&self.head).into_owned();
            text.push_str(&format!("\n[... {} bytes omitted ...]\n", self.dropped));
            text.push_str(&String::from_utf8_lossy(&self.tail));
            return text;
        }
        // Joined before decoding, so a character that straddles the two parts stays whole.
        self.head.append(&mut self.tail);
        String::from_utf8_lossy(&self.head).into_owned()
    }
}

/// Commands running now, by the process id of their shell, for [`stop_all`].
static RUNNING: std::sync::Mutex<Vec<(u32, Group)>> = std::sync::Mutex::new(Vec::new());

/// Kill every command still running. For a signal handler that is about to exit the process:
/// commands have their own process group, so Ctrl-C in the terminal does not reach them.
pub fn stop_all() {
    let running = RUNNING
        .lock()
        .map(|mut running| std::mem::take(&mut *running))
        .unwrap_or_default();
    running.iter().for_each(|(_, group)| group.kill());
}

/// Kills the command's process group when dropped, unless it was released first.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn track(shell: &tokio::process::Child) -> std::io::Result<Self> {
        let Some(leader) = shell.id() else {
            return Ok(Self(None));
        };
        let group = Group::new(shell, leader)?;
        if let Ok(mut running) = RUNNING.lock() {
            running.push((leader, group));
        }
        Ok(Self(Some(leader)))
    }

    fn untrack(&mut self) -> Option<Group> {
        let leader = self.0.take()?;
        let mut running = RUNNING.lock().ok()?;
        let index = running.iter().position(|(other, _)| *other == leader)?;
        Some(running.swap_remove(index).1)
    }

    /// The shell exited by itself. Leave anything it started in the background alone.
    fn release(mut self) {
        self.untrack();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(group) = self.untrack() {
            group.kill();
        }
    }
}

#[cfg(unix)]
struct Group(u32);

#[cfg(unix)]
impl Group {
    fn new(_: &tokio::process::Child, leader: u32) -> std::io::Result<Self> {
        Ok(Self(leader))
    }

    fn kill(&self) {
        if let Some(group) = i32::try_from(self.0)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
    }
}

/// A job object holding the shell and everything it starts. `taskkill /T` is not enough: it
/// follows parent process ids, and Git's `sh` starts programs from a short-lived fork, so their
/// parent is already gone.
///
/// Closing the handle leaves the processes running, so a background process outlives a command
/// that ended by itself.
#[cfg(windows)]
struct Group(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Group {
    /// Takes a shell that was created suspended, and starts it.
    fn new(shell: &tokio::process::Child, leader: u32) -> std::io::Result<Self> {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};

        let process = shell.raw_handle().unwrap_or(std::ptr::null_mut());
        // SAFETY: both arguments may be null: default security and no name.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `job` is a valid handle that nothing else owns.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        // SAFETY: `job` is open, and `shell` keeps `process` open.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        resume(leader)?;
        Ok(Self(job))
    }

    fn kill(&self) {
        use std::os::windows::io::AsRawHandle as _;
        // SAFETY: the job handle is open for as long as `self` lives.
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0.as_raw_handle(), 1)
        };
    }
}

/// Start a process that was created suspended. Tokio does not expose the handle of its main
/// thread, so this looks the thread up.
#[cfg(windows)]
fn resume(process: u32) -> std::io::Result<()> {
    use std::io::Error;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    // SAFETY: takes no pointers.
    let threads = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if threads == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    // SAFETY: `threads` is a valid handle that nothing else owns.
    let threads = unsafe { OwnedHandle::from_raw_handle(threads) };
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = false;
    // SAFETY: the snapshot is open and `entry` has its size set, here and in `Thread32Next`.
    let mut more = unsafe { Thread32First(threads.as_raw_handle(), &mut entry) };
    while more != 0 {
        if entry.th32OwnerProcessID == process {
            // SAFETY: takes no pointers.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if thread.is_null() {
                return Err(Error::last_os_error());
            }
            // SAFETY: `thread` is a valid handle that nothing else owns.
            let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
            // SAFETY: `thread` is open.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(Error::last_os_error());
            }
            resumed = true;
        }
        // SAFETY: as for `Thread32First`.
        more = unsafe { Thread32Next(threads.as_raw_handle(), &mut entry) };
    }
    if resumed {
        Ok(())
    } else {
        Err(Error::other("the new shell has no thread to start"))
    }
}

/// These need Git for Windows' `sh` on `PATH`.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// Appends to `ticks` for 30 seconds from a nested shell, which `taskkill /T` misses.
    const NESTED: &str =
        "sh -c 'for i in $(seq 300); do echo x >> ticks; sleep 0.1; done'; echo done";

    async fn is_ticking(dir: &Path) -> bool {
        let size = || std::fs::metadata(dir.join("ticks")).map_or(0, |meta| meta.len());
        let before = size();
        tokio::time::sleep(Duration::from_secs(2)).await;
        size() > before
    }

    #[tokio::test]
    async fn timeout_kills_nested_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let done = run(NESTED, dir.path(), Duration::from_secs(5))
            .await
            .expect("run");
        assert!(done.timed_out);
        assert!(dir.path().join("ticks").exists(), "the command started");
        assert!(!is_ticking(dir.path()).await);
    }

    #[tokio::test]
    async fn dropping_the_command_kills_nested_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let task = tokio::spawn(async move { run(NESTED, &root, Duration::from_secs(60)).await });
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(is_ticking(dir.path()).await, "the command started");
        task.abort();
        assert!(task.await.is_err_and(|err| err.is_cancelled()));
        assert!(!is_ticking(dir.path()).await);
    }

    #[tokio::test]
    async fn background_process_outlives_a_command_that_ends() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command =
            "(for i in $(seq 60); do echo x >> ticks; sleep 0.1; done) & echo out; exit 3";
        let done = run(command, dir.path(), Duration::from_secs(20))
            .await
            .expect("run");
        assert_eq!(done.exit_code, Some(3));
        assert!(done.text.starts_with("out\n"), "{done:?}");
        assert!(is_ticking(dir.path()).await);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    async fn wait_for(path: &Path) -> String {
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(path)
                && text.ends_with('\n')
            {
                return text.trim().to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} was not written", path.display());
    }

    fn alive(pid: &str) -> bool {
        // A killed process stays visible as a zombie until it is reaped.
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .is_ok_and(|out| {
                let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
                !state.is_empty() && !state.starts_with('Z')
            })
    }

    async fn assert_dies(pid: &str) {
        for _ in 0..200 {
            if !alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("process {pid} is still running");
    }

    #[tokio::test]
    async fn failed_command_keeps_its_output_and_reports_the_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = run_tool("c", "echo out; echo err >&2; exit 3", dir.path(), 10).await;
        assert!(!result.success);
        assert_eq!(result.output, "out\n\nerr\n");
        assert_eq!(
            result.error.as_deref(),
            Some("Command exited with status 3")
        );
    }

    #[tokio::test]
    async fn command_reading_stdin_gets_end_of_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let result = run_tool("c", "cat; echo done", dir.path(), 10).await;
        assert!(result.success, "{result:?}");
        assert_eq!(result.output, "done\n");
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_group_and_keeps_partial_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command = "sleep 60 & echo $! > pid; echo started; wait";
        let result = run_tool("c", command, dir.path(), 1).await;
        assert!(!result.success);
        assert_eq!(result.output, "started\n");
        assert!(
            result
                .error
                .unwrap_or_default()
                .contains("timed out after 1s")
        );
        assert_dies(&wait_for(&dir.path().join("pid")).await).await;
    }

    #[tokio::test]
    async fn dropping_the_command_kills_the_whole_group() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            run_tool("c", "sleep 60 & echo $! > pid; wait", &root, 60).await
        });
        let pid = wait_for(&dir.path().join("pid")).await;
        assert!(alive(&pid));
        task.abort();
        assert_dies(&pid).await;
    }

    #[tokio::test]
    async fn background_process_does_not_hold_the_command_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let started = Instant::now();
        let result = run_tool("c", "sleep 30 & echo $!", dir.path(), 20).await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(result.success, "{result:?}");
        let pid = result.output.lines().next().unwrap_or_default().to_string();
        assert!(result.output.contains("still running"));
        assert!(alive(&pid), "a background process outlives its command");
        let _ = std::process::Command::new("kill").arg(&pid).status();
    }

    #[tokio::test]
    async fn long_output_keeps_both_ends_and_saves_the_rest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let command = "seq 1 4000; echo 'error: buried'; seq 4001 9000; exit 1";
        let result = run_tool("c", command, dir.path(), 20).await;
        assert!(result.output.chars().count() <= MAX_MODEL_CHARS);
        assert!(result.output.starts_with("1\n2\n"));
        assert!(result.output.ends_with("9000\n"));
        assert!(!result.output.contains("buried"));

        let start = result.output.find("output is in ").expect("path note") + 13;
        let end = start + result.output[start..].find(';').expect("path end");
        let path = std::path::PathBuf::from(&result.output[start..end]);
        let full = std::fs::read_to_string(&path).expect("saved output");
        assert!(full.contains("\nerror: buried\n"));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn only_old_saved_outputs_are_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = dir.path().join("nca-output-a.log");
        let non_log = dir.path().join("nca-output-a.txt");
        let other = dir.path().join("notes.log");
        std::fs::write(&saved, "x").expect("write");
        std::fs::write(&non_log, "x").expect("write");
        std::fs::write(&other, "x").expect("write");
        remove_old_outputs(dir.path(), Duration::from_secs(3600));
        assert!(saved.exists());
        std::thread::sleep(Duration::from_millis(20));
        remove_old_outputs(dir.path(), Duration::ZERO);
        assert!(!saved.exists());
        assert!(non_log.exists());
        assert!(other.exists());
    }

    #[test]
    fn capture_keeps_both_ends_of_long_output() {
        let mut capture = Capture::default();
        capture.push(b"start");
        for _ in 0..400 {
            capture.push(&[b'x'; 16 * 1024]);
        }
        capture.push(b"end");
        assert!(capture.head.len() + capture.tail.len() <= HEAD_BYTES + 2 * TAIL_BYTES);
        let text = capture.into_text();
        assert!(text.starts_with("start") && text.ends_with("end"));
        assert!(text.contains("bytes omitted"));
        assert!(text.len() < HEAD_BYTES + TAIL_BYTES + 100);
    }

    #[test]
    fn capture_keeps_a_character_split_between_head_and_tail() {
        let mut capture = Capture::default();
        capture.push(&vec![b'x'; HEAD_BYTES - 1]);
        capture.push("\u{e9}!".as_bytes());
        assert!(capture.into_text().ends_with("x\u{e9}!"));
    }
}
