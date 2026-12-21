//! compiling the generated C, a compiler per core as long as the memory
//! holds them, into a shared library a host loads or a static one a program
//! links in.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Condvar, Mutex};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

/// floating point has to round exactly the way the interpreter does, so
/// nothing may be fused into a multiply-add.
const FLAGS: &[&str] = &["-O2", "-ffp-contract=off", "-fno-math-errno", "-w"];
/// what only matters for ELF and Mach-O, and that compilers for Windows
/// refuse or ignore.
const UNIX_FLAGS: &[&str] = &["-fPIC", "-fvisibility=hidden"];

/// gcc collects its garbage far less often on a machine with a lot of
/// memory, and with that a file of generated code took 7.8 GB at its peak
/// instead of 4.8.
const GCC_FLAGS: &[&str] = &["--param", "ggc-min-expand=20", "--param", "ggc-min-heapsize=65536"];

/// about how many bytes gcc takes at its peak for each byte of generated C
/// it compiles, gcc 16 keeping a whole file of functions in memory took
/// around 450 for one of 2.9 MB.
const GCC_MEMORY_PER_BYTE: u64 = 600;

/// clang optimizes one function at a time, so its peak follows the biggest
/// function in a file far more than the file's size. clang 21 on Android
/// (Monster Hunter Generations' 693 files with a measured peak, on an AYN
/// Thor) took at most 256 MB and 1337 bytes for each byte of the biggest
/// function, which has these above all of them.
const BASE_MEMORY: u64 = 256 << 20;
const MEMORY_PER_FUNCTION_BYTE: u64 = 1400;
/// and what reading the whole file takes, which a table of data with no
/// function (entries.c: 816 MB for 39 MB of C there) is all of.
const MEMORY_PER_FILE_BYTE: u64 = 32;
/// the share of that bound a file counts with until peaks are measured: on
/// the Thor half of the files took under 52% of it and none over 92%, and
/// one that goes over is paused (below). counting with all of it ran the
/// biggest files one at a time, 50% slower in all than the build before.
const FIRST_SHARE: f64 = 0.8;
/// once this many files have a measured peak, files count with the share
/// of the bound that this part of them stayed under, for the device and
/// game being built.
const LEARN_AFTER: usize = 20;
const LEARN_QUANTILE: f64 = 0.9;

/// what to leave of the memory there is for everything else.
const RESERVE: u64 = 1 << 30;

/// with less than this to spare, which the estimates should have kept
/// from happening, the newest compiler is paused (Linux and Android).
const PAUSE_BELOW: u64 = RESERVE / 2;
/// a paused compiler goes on once this much is spare again.
const RESUME_ABOVE: u64 = RESERVE;
/// with less than this, the newest paused compiler is stopped, and its
/// file compiled again later on its own.
const STOP_BELOW: u64 = RESERVE / 4;
/// how often the memory is looked at for pausing, and at the latest for
/// starting another compiler.
const WATCH_EVERY: Duration = Duration::from_millis(250);
const RECHECK_EVERY: Duration = Duration::from_secs(1);

/// what progress hears after each file: how many are done and of how
/// many, and the file when its object was written, answering whether to
/// go on.
pub type Progress<'a> = &'a (dyn Fn(usize, usize, Option<&str>) -> bool + Sync);

/// a C compiler: a program, and the arguments that go before the rest,
/// none for gcc, cc for zig, whose compiler is zig cc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiler {
    pub program: PathBuf,
    pub leading: Vec<String>,
}

impl Compiler {
    pub fn new(program: impl Into<PathBuf>, leading: &[&str]) -> Compiler {
        Compiler { program: program.into(), leading: leading.iter().map(|arg| arg.to_string()).collect() }
    }

    /// the compiler CC names, or else the first of the usual ones that runs.
    /// on Windows MinGW's gcc comes first, it links a DLL with nothing else
    /// installed.
    pub fn find() -> Option<Compiler> {
        if let Some(named) = std::env::var("CC").ok().filter(|named| !named.trim().is_empty()) {
            return Some(Compiler::named(&named));
        }
        let compilers: &[&str] = if cfg!(windows) { &["gcc", "clang", "cc"] } else { &["cc", "gcc", "clang"] };
        compilers.iter().map(|name| Compiler::new(name, &[])).find(Compiler::runs)
    }

    /// what CC holds: a program, or a program and the arguments that go
    /// first, separated by spaces, like zig cc.
    fn named(value: &str) -> Compiler {
        if Path::new(value).exists() {
            return Compiler::new(value, &[]);
        }
        let mut words = value.split_whitespace();
        let program = words.next().unwrap_or(value);
        Compiler { program: program.into(), leading: words.map(str::to_owned).collect() }
    }

    /// whether it runs, asked for its version.
    pub fn runs(&self) -> bool {
        self.command().arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    }

    /// a command that runs it, its leading arguments given, which ends with
    /// the process that started it.
    fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.leading);
        die_with_parent(&mut command);
        command
    }

    /// whether it is gcc, whose options for its garbage the others refuse.
    fn is_gcc(&self) -> bool {
        let output = self.command().arg("--version").output();
        output.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("Free Software Foundation"))
    }

    /// how it is called, for messages.
    pub fn describe(&self) -> String {
        std::iter::once(self.program.display().to_string()).chain(self.leading.iter().cloned()).collect::<Vec<_>>().join(" ")
    }
}

/// makes command run below normal priority, so that a game being played
/// keeps the processor while it compiles.
#[cfg(unix)]
fn lower(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setpriority is safe to call between fork and exec
    unsafe {
        command.pre_exec(|| {
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            Ok(())
        });
    }
}

#[cfg(windows)]
fn lower(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
    command.creation_flags(BELOW_NORMAL_PRIORITY_CLASS);
}

#[cfg(not(any(unix, windows)))]
fn lower(_: &mut Command) {}

/// the memory the system has to spare, MemAvailable on Linux and Android and the free
/// physical memory on Windows, or none when it can't tell.
fn spare_memory() -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = info.lines().find(|line| line.starts_with("MemAvailable:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct MemoryStatus {
            length: u32,
            load: u32,
            total_physical: u64,
            available_physical: u64,
            total_page_file: u64,
            available_page_file: u64,
            total_virtual: u64,
            available_virtual: u64,
            available_extended_virtual: u64,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
        }
        // SAFETY: the struct is MEMORYSTATUSEX, with its length filled in
        unsafe {
            let mut status: MemoryStatus = std::mem::zeroed();
            status.length = std::mem::size_of::<MemoryStatus>() as u32;
            (GlobalMemoryStatusEx(&mut status) != 0).then_some(status.available_physical)
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", windows)))]
    None
}

/// the compiler to build with, the one given or else the one find() picks,
/// when it runs.
pub fn check(given: Option<&Compiler>) -> Result<Compiler, String> {
    let compiler = given.cloned().or_else(Compiler::find);
    if let Some(compiler) = compiler.as_ref().filter(|compiler| compiler.runs()) {
        return Ok(compiler.clone());
    }
    let name = compiler.map(|compiler| compiler.describe()).unwrap_or_else(|| if cfg!(windows) { "gcc" } else { "cc" }.to_owned());
    let suggestion = if cfg!(windows) {
        "install MinGW-w64's gcc, from MSYS2 or WinLibs, or LLVM's clang"
    } else {
        "install one such as gcc or clang"
    };
    Err(format!("there is no C compiler ({name}), {suggestion}, or name it in CC"))
}

/// compiles sources, file names inside dir, and links them into library,
/// telling progress how many of them are done after each one. in the
/// background the compilers run below normal priority and leave a core.
pub fn compile(
    compiler: &Compiler,
    dir: &Path,
    sources: &[String],
    library: &Path,
    progress: Progress,
    background: bool,
) -> Result<(), String> {
    shared(compiler, &objects(compiler, dir, sources, progress, background)?, library)
}

/// compiles sources, file names inside dir, each into an object beside it,
/// stopping when progress says so. the biggest file starts first that the
/// memory there is to spare now, less what the running ones are still likely
/// to grow by, holds, and there is always one running, so a
/// machine with little memory builds slower instead of running out of it.
/// on Linux and Android, when the memory runs low all the same, the newest
/// compiler is paused until it comes back, and as a last resort stopped and
/// its file compiled again on its own once the others are done.
pub fn objects(
    compiler: &Compiler,
    dir: &Path,
    sources: &[String],
    progress: Progress,
    background: bool,
) -> Result<Vec<PathBuf>, String> {
    let gcc = compiler.is_gcc();
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    let jobs = if background { cores.saturating_sub(1).max(1) } else { cores };
    let estimates: Vec<u64> = sources.iter().map(|source| std::fs::read(dir.join(source)).map_or(0, |text| need(&text, gcc))).collect();
    // the biggest first, so that none of them starts last and holds the
    // others up
    let mut queue: Vec<usize> = (0..sources.len()).collect();
    queue.sort_by_key(|&i| Reverse(estimates[i]));

    let state = Mutex::new(Schedule::new(queue, estimates));
    let changed = Condvar::new();
    let done = AtomicUsize::new(0);
    let stopped = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let failures = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..jobs)
            .map(|_| {
                scope.spawn(|| loop {
                    let index = {
                        let mut state = state.lock().unwrap();
                        loop {
                            if stopped.load(Ordering::Relaxed) || state.is_done() {
                                break None;
                            }
                            if let Some(index) = state.start(spare_memory(), process_memory) {
                                break Some(index);
                            }
                            state = changed.wait_timeout(state, RECHECK_EVERY).unwrap().0;
                        }
                    };
                    let Some(index) = index else { break };
                    let source = &sources[index];
                    let path = dir.join(source);
                    let mut command = compiler.command();
                    if background {
                        lower(&mut command);
                    }
                    let spawned = command
                        .args(FLAGS)
                        .args(if gcc { GCC_FLAGS } else { &[] })
                        .args(if cfg!(windows) { &[][..] } else { UNIX_FLAGS })
                        .arg("-I")
                        .arg(dir)
                        .arg("-c")
                        .arg(&path)
                        .arg("-o")
                        .arg(path.with_extension("o"))
                        .spawn();
                    let (compiled, peak, requeued) = match spawned {
                        Ok(child) => {
                            state.lock().unwrap().spawned(index, child.id());
                            let mut requeued = false;
                            let (compiled, peak) = finish(child, || requeued = state.lock().unwrap().ended(index));
                            (compiled, peak, requeued)
                        }
                        Err(_) => (false, None, state.lock().unwrap().ended(index)),
                    };
                    if requeued {
                        changed.notify_all();
                        continue;
                    }
                    if compiled {
                        if let Some(peak) = peak {
                            state.lock().unwrap().measured(index, peak);
                        }
                    } else {
                        failures.lock().unwrap().push(source.clone());
                    }
                    if !progress(done.fetch_add(1, Ordering::Relaxed) + 1, sources.len(), compiled.then_some(source.as_str())) {
                        stopped.store(true, Ordering::Relaxed);
                        // a paused compiler would never end
                        state.lock().unwrap().stop_paused();
                    }
                    changed.notify_all();
                })
            })
            .collect();
        if cfg!(unix) && spare_memory().is_some() {
            scope.spawn(|| {
                while !finished.load(Ordering::Relaxed) {
                    std::thread::sleep(WATCH_EVERY);
                    let Some(spare) = spare_memory() else { continue };
                    if state.lock().unwrap().watch(spare) {
                        changed.notify_all();
                    }
                }
            });
        }
        for worker in workers {
            // a worker that panicked takes the scope down with it as it ends
            let _ = worker.join();
        }
        finished.store(true, Ordering::Relaxed);
    });
    if stopped.into_inner() {
        return Err("stopped".to_owned());
    }
    let failures = failures.into_inner().unwrap();
    if !failures.is_empty() {
        return Err(format!("{} failed to compile, {}", failures.len(), failures.join(" ")));
    }
    Ok(sources.iter().map(|source| dir.join(source).with_extension("o")).collect())
}

/// the memory compiling the C in text is likely to take at its peak.
fn need(text: &[u8], gcc: bool) -> u64 {
    let size = text.len() as u64;
    if gcc {
        return size * GCC_MEMORY_PER_BYTE;
    }
    BASE_MEMORY + largest_function(text) as u64 * MEMORY_PER_FUNCTION_BYTE + size * MEMORY_PER_FILE_BYTE
}

/// the length of the longest function in generated C. codegen's
/// write_function starts each with an unindented line that takes the
/// Context and ends in "{", and ends it with a line holding only "}". none
/// for C written another way, which counts by its size only.
pub(crate) fn largest_function(text: &[u8]) -> usize {
    let mut largest = 0;
    let mut start = None;
    let mut at = 0;
    for line in text.split(|&byte| byte == b'\n') {
        let content = line.strip_suffix(b"\r").unwrap_or(line);
        match start {
            None if starts_function(content) => start = Some(at),
            Some(from) if content == b"}" => {
                largest = largest.max(at + line.len() - from);
                start = None;
            }
            _ => {}
        }
        at += line.len() + 1;
    }
    largest
}

/// whether codegen starts a function with line, whatever it takes besides
/// the Context. one written on a single line ends in "}", and is too short
/// to count.
fn starts_function(line: &[u8]) -> bool {
    const PARAMETER: &[u8] = b"(Context *ctx";
    line.ends_with(b") {") && !line[0].is_ascii_whitespace() && line.windows(PARAMETER.len()).any(|part| part == PARAMETER)
}

/// a compiler started for a file, while it runs.
struct Job {
    index: usize,
    /// none until it has been spawned
    pid: Option<u32>,
    paused: bool,
    /// stopped for the memory, its file to be compiled again on its own
    stopped: bool,
}

impl Job {
    /// whether watch can signal it: spawned and not stopped already.
    fn signalable(&self) -> bool {
        self.pid.is_some() && !self.stopped
    }
}

/// what the workers share: the files still to start, biggest first, the
/// compilers running, oldest first, and what each file is likely to take.
struct Schedule {
    queue: Vec<usize>,
    running: Vec<Job>,
    estimates: Vec<u64>,
    /// files to compile with nothing else running
    alone: Vec<bool>,
    /// measured peak over estimate, of each file compiled
    ratios: Vec<f64>,
    /// the share of its estimate a file counts with
    scale: f64,
}

/// what watch does to a compiler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Pause,
    Resume,
    Stop,
}

impl Schedule {
    fn new(queue: Vec<usize>, estimates: Vec<u64>) -> Schedule {
        let alone = vec![false; estimates.len()];
        Schedule { queue, running: Vec::new(), estimates, alone, ratios: Vec::new(), scale: FIRST_SHARE }
    }

    fn need(&self, index: usize) -> u64 {
        (self.estimates[index] as f64 * self.scale) as u64
    }

    /// whether no file is left to start and none is running, which could
    /// still have to be compiled again.
    fn is_done(&self) -> bool {
        self.queue.is_empty() && self.running.is_empty()
    }

    /// the biggest file still to start that fits in the memory there is
    /// room for now, taken as running, with spare memory to spare and
    /// memory saying what a running compiler takes. one always runs.
    fn start(&mut self, spare: Option<u64>, memory: impl Fn(u32) -> Option<u64>) -> Option<usize> {
        let at = if self.running.is_empty() {
            (!self.queue.is_empty()).then_some(0)?
        } else {
            if self.running.iter().any(|job| self.alone[job.index] || job.paused || job.stopped) {
                return None;
            }
            let room = self.room(spare, memory);
            self.queue.iter().position(|&index| !self.alone[index] && room.is_none_or(|room| self.need(index) <= room))?
        };
        let index = self.queue.remove(at);
        self.running.push(Job { index, pid: None, paused: false, stopped: false });
        Some(index)
    }

    /// the memory another compiler may take now: what is spare, less the
    /// reserve and what the running ones still have to take, or no limit
    /// when the system doesn't tell (a compiler per core, as before).
    fn room(&self, spare: Option<u64>, memory: impl Fn(u32) -> Option<u64>) -> Option<u64> {
        let spare = spare?;
        // where the system doesn't tell what one takes now, all of it:
        // counted twice, as the spare memory is already less by it, which
        // errs on the safe side
        let growth: u64 = self
            .running
            .iter()
            .map(|job| self.need(job.index).saturating_sub(job.pid.and_then(&memory).unwrap_or(0)))
            .sum();
        Some(spare.saturating_sub(RESERVE + growth))
    }

    fn spawned(&mut self, index: usize, pid: u32) {
        if let Some(job) = self.running.iter_mut().find(|job| job.index == index) {
            job.pid = Some(pid);
        }
    }

    /// takes index's compiler off the running ones, before its process is
    /// reaped (so that watch can't signal another process that gets its
    /// pid), and says whether it was stopped, its file put back to be
    /// compiled again on its own.
    fn ended(&mut self, index: usize) -> bool {
        let Some(at) = self.running.iter().position(|job| job.index == index) else { return false };
        let job = self.running.remove(at);
        if job.stopped {
            self.queue.push(index);
            self.alone[index] = true;
        }
        job.stopped
    }

    fn measured(&mut self, index: usize, peak: u64) {
        self.ratios.push(peak as f64 / self.estimates[index].max(1) as f64);
        if self.ratios.len() >= LEARN_AFTER {
            let mut ratios = self.ratios.clone();
            ratios.sort_by(f64::total_cmp);
            self.scale = ratios[((ratios.len() as f64 * LEARN_QUANTILE) as usize).min(ratios.len() - 1)];
        }
    }

    /// what to do about the memory there is to spare: pause the newest
    /// compiler that runs while another runs too, stop the newest paused one
    /// when even that was not enough, or let the oldest paused one go on,
    /// which it always does when none runs: paused compilers keep their
    /// memory, so with none running nothing would end to free it.
    fn decide(&self, spare: u64) -> Option<(usize, Action)> {
        let paused = |i: &usize| self.running[*i].signalable() && self.running[*i].paused;
        let active: Vec<usize> =
            (0..self.running.len()).filter(|&i| self.running[i].signalable() && !self.running[i].paused).collect();
        if active.is_empty() || spare >= RESUME_ABOVE {
            return (0..self.running.len()).find(paused).map(|i| (i, Action::Resume));
        }
        if spare >= PAUSE_BELOW {
            return None;
        }
        if active.len() >= 2 {
            return active.last().map(|&i| (i, Action::Pause));
        }
        if spare < STOP_BELOW {
            return (0..self.running.len()).rev().find(paused).map(|i| (i, Action::Stop));
        }
        None
    }

    /// does what decide says, answering whether it did anything.
    fn watch(&mut self, spare: u64) -> bool {
        let Some((at, action)) = self.decide(spare) else { return false };
        let job = &mut self.running[at];
        let Some(pid) = job.pid else { return false };
        let sent = signal(pid, action);
        match action {
            Action::Pause => job.paused = sent,
            Action::Resume => job.paused = !sent,
            Action::Stop => job.stopped = sent,
        }
        true
    }

    /// stops the paused compilers, when the build is being stopped.
    fn stop_paused(&mut self) {
        for job in self.running.iter_mut().filter(|job| job.paused) {
            if let Some(pid) = job.pid {
                job.stopped = signal(pid, Action::Stop);
            }
        }
    }
}

/// sends a compiler a signal, answering whether it went.
#[cfg(unix)]
fn signal(pid: u32, action: Action) -> bool {
    let number = match action {
        Action::Pause => libc::SIGSTOP,
        Action::Resume => libc::SIGCONT,
        Action::Stop => libc::SIGKILL,
    };
    // SAFETY: kill only sends a signal, to a compiler this process started
    // and has not reaped yet
    unsafe { libc::kill(pid as libc::pid_t, number) == 0 }
}

#[cfg(not(unix))]
fn signal(_: u32, _: Action) -> bool {
    false
}

/// the memory a process takes now (its resident set), where the system
/// tells.
fn process_memory(pid: u32) -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
        let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kib * 1024)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = pid;
        None
    }
}

/// waits for a compiler to end, answering whether it compiled and, where
/// the system tells, the most memory it took. gone runs once it has ended
/// and before its process is reaped, while its pid is still its own.
#[cfg(unix)]
fn finish(child: Child, gone: impl FnOnce()) -> (bool, Option<u64>) {
    let pid = child.id() as libc::pid_t;
    loop {
        // SAFETY: an all-zero siginfo_t is valid, and waitid only writes it
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: WNOWAIT leaves the child to be reaped below
        let waited = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if waited == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break;
        }
    }
    gone();
    let mut status = 0;
    // SAFETY: an all-zero rusage is valid, and wait4 only writes it
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let reaped = loop {
        // SAFETY: reaps the child this process started, writing status and usage
        let reaped = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
        if reaped != -1 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            break reaped;
        }
    };
    // reaped here, so child has nothing left to wait for
    drop(child);
    if reaped != pid {
        return (false, None);
    }
    let compiled = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    // ru_maxrss counts kilobytes on Linux and Android, bytes on macOS
    let peak = if cfg!(any(target_os = "linux", target_os = "android")) { usage.ru_maxrss as u64 * 1024 } else { usage.ru_maxrss as u64 };
    (compiled, Some(peak))
}

#[cfg(not(unix))]
fn finish(mut child: Child, gone: impl FnOnce()) -> (bool, Option<u64>) {
    let status = child.wait();
    gone();
    (status.is_ok_and(|status| status.success()), None)
}

/// has a compiler die when the process that started it does, which Android
/// ends to free memory, so that compilers don't run on with nothing waiting
/// for them. (the thread that started it, strictly, which waits for it.)
#[cfg(any(target_os = "linux", target_os = "android"))]
fn die_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl is safe to call between fork and exec
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn die_with_parent(_: &mut Command) {}

/// links objects into a shared library. on Windows gcc's runtime goes in
/// with it, so the DLL needs no other DLL beside it.
pub fn shared(compiler: &Compiler, objects: &[PathBuf], library: &Path) -> Result<(), String> {
    let mut command = compiler.command();
    if cfg!(windows) && compiler.is_gcc() {
        command.arg("-static-libgcc");
    }
    let library = std::path::absolute(library).map_err(|e| format!("linking failed, {e}"))?;
    let objects = from_folder(&mut command, objects);
    finished(command.arg("-shared").arg("-o").arg(library).args(objects).status(), "linking")
}

/// has command run in the folder objects are all in and gives their names
/// from there, their whole paths when they are not in one. a command line
/// on Windows holds 32767 characters, which the whole paths of the 600
/// objects of Monster Hunter 3 Ultimate or Pokémon Sun pass.
fn from_folder(command: &mut Command, objects: &[PathBuf]) -> Vec<PathBuf> {
    let folder = objects.first().and_then(|object| object.parent()).filter(|folder| !folder.as_os_str().is_empty());
    match folder.filter(|folder| objects.iter().all(|object| object.parent() == Some(*folder))) {
        Some(folder) => {
            command.current_dir(folder);
            objects.iter().map(|object| object.file_name().map_or_else(|| object.clone(), PathBuf::from)).collect()
        }
        None => objects.to_vec(),
    }
}

/// what a tool's run came to, an error saying why when it failed.
fn finished(status: std::io::Result<ExitStatus>, what: &str) -> Result<(), String> {
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("{what} failed, {status}")),
        Err(error) => Err(format!("{what} failed, {error}")),
    }
}

/// puts objects into a static library.
pub fn archive(objects: &[PathBuf], library: &Path) -> Result<(), String> {
    // ar adds to what is there, which could hold objects no longer built
    if library.exists() {
        std::fs::remove_file(library).map_err(|e| format!("could not replace {}, {e}", library.display()))?;
    }
    let ar = std::env::var("AR")
        .ok()
        .filter(|name| !name.is_empty())
        .or_else(|| ["ar", "llvm-ar"].into_iter().find(|tool| Compiler::new(tool, &[]).runs()).map(str::to_owned))
        .unwrap_or_else(|| "ar".to_owned());
    let library = std::path::absolute(library).map_err(|e| format!("archiving failed, {e}"))?;
    let mut command = Command::new(&ar);
    let objects = from_folder(&mut command, objects);
    finished(command.arg("rcs").arg(library).args(objects).status(), "archiving")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cc_names_a_program_and_what_goes_before_the_rest() {
        assert_eq!(Compiler::named("zig cc"), Compiler::new("zig", &["cc"]));
        assert_eq!(Compiler::named("gcc"), Compiler::new("gcc", &[]));
        // a program that is there stays whole, spaces and all
        let dir = std::env::temp_dir().join(format!("3dsrecomp cc {}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let program = dir.join("my cc");
        std::fs::write(&program, b"").unwrap();
        assert_eq!(Compiler::named(program.to_str().unwrap()), Compiler::new(&program, &[]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// a big game's objects link however long their paths are, on Windows
    /// too, where a command line holds 32767 characters.
    #[test]
    fn objects_link_however_long_their_paths_are() {
        let Some(compiler) = Compiler::find() else { return };
        let folder = format!("3dsrecomp {}{}", "a folder with a long name ".repeat(3), std::process::id());
        let dir = std::env::temp_dir().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let sources: Vec<String> = (0..400).map(|i| format!("code{i:03}.c")).collect();
        for (i, source) in sources.iter().enumerate() {
            std::fs::write(dir.join(source), format!("int f{i}(void) {{ return {i}; }}\n")).unwrap();
        }
        let length: usize = sources.iter().map(|source| dir.join(source).with_extension("o").as_os_str().len() + 1).sum();
        assert!(length > 32_767, "the whole paths would not fit on a command line on Windows");
        let library = dir.join(if cfg!(windows) { "many.dll" } else { "libmany.so" });
        compile(&compiler, &dir, &sources, &library, &|_, _, _| true, false).unwrap();
        assert!(library.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// the biggest function counts, from its first line to its closing
    /// brace, and C written another way counts by its size only.
    #[test]
    fn the_biggest_function_sets_a_files_estimate() {
        let small = "static inline uint32_t original_0x00100000(Context *ctx) {\n    return 0;\n}\n";
        let big = "RECOMP_HIDDEN uint32_t t_00100010_d(Context *ctx, uint32_t target) {\n    if (x) {\n        y();\n    }\n    return 1;\n}\n";
        let text = format!("#include \"recomp.h\"\n\n{small}\n{big}");
        // up to its closing brace, without the line's end
        assert_eq!(largest_function(text.as_bytes()), big.len() - 1);
        assert_eq!(largest_function(text.replace('\n', "\r\n").as_bytes()), big.replace('\n', "\r\n").len() - 1);
        let table = "const Entry recomp_entries[] = {\n    {0x00100000u, f_00100000},\n};\n";
        assert_eq!(largest_function(table.as_bytes()), 0);
        assert_eq!(need(table.as_bytes(), false), BASE_MEMORY + table.len() as u64 * MEMORY_PER_FILE_BYTE);
        assert_eq!(need(text.as_bytes(), true), text.len() as u64 * GCC_MEMORY_PER_BYTE);
    }

    const MB: u64 = 1 << 20;

    /// a schedule of files with these estimates, in this order, counting
    /// with the estimates as they are.
    fn schedule(estimates: &[u64]) -> Schedule {
        let mut state = Schedule::new((0..estimates.len()).collect(), estimates.to_vec());
        state.scale = 1.0;
        state
    }

    /// a compiler starts while the spare memory, less what the running ones
    /// still grow by, holds it, and one always runs.
    #[test]
    fn a_compiler_starts_while_the_memory_holds_it() {
        let mut state = schedule(&[2000 * MB, 500 * MB, 500 * MB]);
        let unknown = |_| None;
        // one always runs, however little there is
        assert_eq!(state.start(Some(0), unknown), Some(0));
        state.spawned(0, 10);
        // 2000 MB still to grow, plus the reserve, leaves 476 MB of 3500
        assert_eq!(state.start(Some(3500 * MB), unknown), None);
        // grown by 1500 MB already: 500 more is all it still takes, which
        // leaves 1976 MB for the next
        let grown = |_| Some(1500 * MB);
        assert_eq!(state.start(Some(3500 * MB), grown), Some(1));
        // a system that doesn't tell: a compiler per core
        assert_eq!(state.start(None, unknown), Some(2));
        assert_eq!(state.start(None, unknown), None, "nothing left");
        assert!(!state.is_done());
        for index in 0..3 {
            assert!(!state.ended(index));
        }
        assert!(state.is_done());
    }

    /// a file too big for the memory there is waits, and a smaller one
    /// behind it that fits starts in its place.
    #[test]
    fn a_smaller_file_starts_while_a_bigger_one_waits() {
        let mut state = schedule(&[3000 * MB, 2800 * MB, 400 * MB]);
        assert_eq!(state.start(Some(4000 * MB), |_| None), Some(0));
        // 3000 MB still to grow and the reserve leave 976 MB of 5000
        assert_eq!(state.start(Some(5000 * MB), |_| None), Some(2));
        assert_eq!(state.start(Some(5000 * MB), |_| None), None);
        assert!(!state.ended(0));
        assert!(!state.ended(2));
        assert_eq!(state.start(Some(0), |_| None), Some(1));
    }

    /// files count with the first share of their estimate until enough
    /// peaks are measured, then with the share most of them stayed under.
    #[test]
    fn measured_peaks_set_the_share_files_count_with() {
        let mut state = Schedule::new(vec![0], vec![1000 * MB]);
        assert_eq!(state.need(0), (1000.0 * MB as f64 * FIRST_SHARE) as u64);
        for _ in 0..LEARN_AFTER - 3 {
            state.measured(0, 300 * MB);
        }
        state.measured(0, 1200 * MB);
        state.measured(0, 1200 * MB);
        assert_eq!(state.scale, FIRST_SHARE, "too few peaks yet");
        state.measured(0, 1200 * MB);
        assert_eq!(state.scale, 1.2, "3 of 20 went to 1.2");
        // more under it leave those 3 above the 90th percentile
        for _ in 0..LEARN_AFTER {
            state.measured(0, 300 * MB);
        }
        assert_eq!(state.scale, 0.3);
    }

    /// short of memory the newest compiler is paused while another runs,
    /// the newest paused one stopped when that isn't enough, and the oldest
    /// paused one goes on once there is enough again.
    #[test]
    fn low_memory_pauses_then_stops_the_newest() {
        let mut state = schedule(&[MB, MB, MB]);
        for pid in 0..3 {
            state.start(None, |_| None);
            state.spawned(pid as usize, 100 + pid);
        }
        assert_eq!(state.decide(RESERVE), None, "enough");
        assert_eq!(state.decide(PAUSE_BELOW - 1), Some((2, Action::Pause)));
        state.running[2].paused = true;
        assert_eq!(state.decide(PAUSE_BELOW - 1), Some((1, Action::Pause)));
        state.running[1].paused = true;
        // one runs: it is never paused
        assert_eq!(state.decide(PAUSE_BELOW - 1), None);
        assert_eq!(state.decide(STOP_BELOW - 1), Some((2, Action::Stop)));
        assert_eq!(state.decide(RESUME_ABOVE - 1), None, "between the two: wait");
        assert_eq!(state.decide(RESUME_ABOVE), Some((1, Action::Resume)));
        // nothing new starts while one is paused
        state.queue.push(0);
        assert_eq!(state.start(Some(u64::MAX), |_| None), None);
    }

    /// with every compiler left paused, the oldest goes on however little
    /// memory there is, as none would end to free it.
    #[test]
    fn a_paused_compiler_goes_on_when_none_runs() {
        let mut state = schedule(&[MB, MB]);
        for pid in 0..2 {
            state.start(None, |_| None);
            state.spawned(pid as usize, 100 + pid);
        }
        state.running[1].paused = true;
        assert!(!state.ended(0));
        assert_eq!(state.decide(PAUSE_BELOW + 1), Some((0, Action::Resume)));
        assert_eq!(state.decide(0), Some((0, Action::Resume)));
    }

    /// a stopped compiler's file goes back to be compiled again, with
    /// nothing else running.
    #[test]
    fn a_stopped_file_is_compiled_again_on_its_own() {
        let mut state = schedule(&[MB, MB]);
        assert_eq!(state.start(None, |_| None), Some(0));
        assert_eq!(state.start(None, |_| None), Some(1));
        state.running[1].stopped = true;
        assert!(state.ended(1));
        assert_eq!(state.start(None, |_| None), None, "not while another runs");
        assert!(!state.ended(0));
        assert_eq!(state.start(None, |_| None), Some(1));
        state.queue.push(0);
        assert_eq!(state.start(None, |_| None), None, "nothing beside it");
        state.queue.clear();
        assert!(!state.ended(1));
        assert!(state.is_done());
    }

    #[test]
    fn a_compiler_that_does_not_run_is_turned_down() {
        let error = check(Some(&Compiler::new("/nowhere/cc", &[]))).unwrap_err();
        assert!(error.starts_with("there is no C compiler (/nowhere/cc)"), "{error}");
    }
}
