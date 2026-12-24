//! Each SVG is drawn in a process of its own, with limits on its time and
//! memory, so that a bad file cannot slow down or stop smd.
//!
//! The process is smd itself, started under the name [`NAME`]. It has a pipe
//! to smd and one back, and nothing else: no other open files, no
//! environment, no terminal and nowhere to print. smd sends the SVG as a
//! frame (a tag, a length and that many bytes) and gets a PNG back. A process
//! drawing a local SVG may first ask for files the SVG names, which smd reads
//! for it. One that runs into a limit, crashes or answers anything else gives
//! no image. Only one that runs out of memory is tried again, with more of it
//! and then also smaller, one such SVG at a time.
//!
//! The process is ended when its SVG is no longer wanted. It ends when smd
//! does, however that ends, as its input then ends.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::images::{self, Png};
use crate::mermaid::{Slots, kill_group};

/// What smd is called when it is started to draw an SVG.
const NAME: &str = "smd-svg";

/// What the process says first. After an upgrade the file started can be
/// another version of smd, which draws all the same if it says the same.
/// Raise the number when the arguments, the frames or the codes the process
/// ends with change, and only then.
const HELLO: &[u8] = b"smd-svg 1\n";

/// The error of an SVG that hit a limit or is no longer wanted: trying again
/// would not help. One that cannot be read has another.
pub const GIVEN_UP: &str = "SVG: given up on";

/// How long an SVG may take. This is for a process that waits, as on a busy
/// machine one that works can take far longer than [`CPU`].
const TIME: Duration = Duration::from_secs(60);

/// The processor time it may take, in seconds.
const CPU: u64 = 15;

/// When the process ends by itself, in seconds, if smd has not ended it.
const ALARM: u32 = 90;

/// The memory it may take at first, in bytes, and when that was too little.
const MEMORY: u64 = 256 << 20;
const MORE_MEMORY: u64 = 5 << 28;

/// The stack it is drawn with. What is not used takes no memory.
pub const STACK: usize = 128 << 20;

/// The largest file read for an SVG, and the most for all it names.
const MAX_FILE: u64 = 64 << 20;
const MAX_FILES: u64 = 256 << 20;

/// How the process ends when it runs into its memory limit, when it cannot
/// draw the SVG, and when it crashes.
const OUT_OF_MEMORY: i32 = 3;
const FAILED: i32 = 4;
const CRASHED: i32 = 5;

/// The processes running at once with [`MEMORY`], each keeping a core busy,
/// and with [`MORE_MEMORY`].
static RUNNING: Slots = Slots::new(4);
static RUNNING_LARGE: Slots = Slots::new(1);

// From smd: the SVG, or a file it was asked for.
const WEB: u8 = b'w';
const LOCAL: u8 = b'l';
const FOUND: u8 = b'f';
const NOT_FOUND: u8 = b'n';
// To smd: a file's name, or the picture.
const FILE: u8 = b'?';
const PNG: u8 = b'p';

fn send(to: &mut impl Write, tag: u8, bytes: &[u8]) -> io::Result<()> {
    to.write_all(&[tag])?;
    to.write_all(&(bytes.len() as u64).to_le_bytes())?;
    to.write_all(bytes)?;
    to.flush()
}

/// The next frame, if it holds no more than `most` bytes.
fn receive(from: &mut impl Read, most: u64) -> io::Result<(u8, Vec<u8>)> {
    let (mut tag, mut len) = ([0], [0; 8]);
    from.read_exact(&mut tag)?;
    from.read_exact(&mut len)?;
    let len = u64::from_le_bytes(len);
    if len > most {
        return Err(ErrorKind::InvalidData.into());
    }
    // Room is made as the bytes come, not for what the frame claims.
    let mut bytes = Vec::new();
    from.take(len).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok((tag[0], bytes))
}

/// Draw `svg` as a PNG. One from the web has no `dir`, and may only use
/// images inside itself; a local one may use files, found from `dir`.
pub fn draw(svg: Vec<u8>, dir: Option<PathBuf>) -> Result<Png, String> {
    // The test program is not smd, so it cannot be started to draw one.
    #[cfg(test)]
    if let Some(drawn) = tests::draw_here(&svg, dir.as_deref()) {
        return drawn;
    }
    draw_with(command, svg, dir, TIME).map_err(|failure| match failure {
        Failure::Other(e) => format!("SVG: {e}"),
        Failure::Memory | Failure::GivenUp => GIVEN_UP.into(),
    })
}

/// Why a process made no picture.
#[derive(Debug, PartialEq)]
enum Failure {
    /// It ran out of memory.
    Memory,
    /// It ran into another limit, crashed, answered with anything else, or
    /// was no longer wanted.
    GivenUp,
    /// It did not start, or could not draw the SVG.
    Other(String),
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Failure {
        Failure::Other(e.to_string())
    }
}

/// smd, started to draw an SVG with `memory`, its sides divided by `shrink`.
fn command(memory: u64, shrink: u8) -> io::Result<Command> {
    // On Linux this is the smd that is running, even when an upgrade has
    // replaced its file.
    let smd = if cfg!(target_os = "linux") {
        PathBuf::from("/proc/self/exe")
    } else {
        // Where smd was started from, which can be relative to its folder.
        std::path::absolute(std::env::current_exe()?)?
    };
    let mut command = Command::new(smd);
    command.arg0(NAME);
    command.args([memory.to_string(), shrink.to_string()]);
    Ok(command)
}

/// The picture made by the process `command` starts, which is tried again
/// only if it ran out of [`MEMORY`]: with more, and then smaller too.
fn draw_with(
    command: impl Fn(u64, u8) -> io::Result<Command>,
    svg: Vec<u8>,
    dir: Option<PathBuf>,
    time: Duration,
) -> Result<Png, Failure> {
    let svg: Arc<[u8]> = svg.into();
    let run = |memory, shrink| {
        let command = command(memory, shrink)?;
        run(command, memory, svg.clone(), dir.clone(), time)
    };
    let place = |slots: &'static Slots| {
        let slot = slots.take_while(images::still_wanted);
        slot.ok_or(Failure::GivenUp)
    };
    // The place is given back before the wait for the other.
    let slot = place(&RUNNING)?;
    let mut drawn = run(MEMORY, 1);
    drop(slot);
    if drawn == Err(Failure::Memory) {
        let _slot = place(&RUNNING_LARGE)?;
        drawn = run(MORE_MEMORY, 1);
        if drawn == Err(Failure::Memory) {
            drawn = run(MORE_MEMORY, 2);
        }
    }
    drawn
}

/// The answer of `command`, started with `memory`, which is ended if it takes
/// longer than `time` or is no longer wanted.
fn run(
    mut command: Command,
    memory: u64,
    svg: Arc<[u8]>,
    dir: Option<PathBuf>,
    time: Duration,
) -> Result<Png, Failure> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir("/")
        .env_clear();
    // Its own session, so it has no terminal to reach.
    // SAFETY: setsid may be called between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    };
    let mut child = command.spawn()?;
    let pipes = child.stdin.take().zip(child.stdout.take());
    let most = largest_answer(memory);
    let (tx, rx) = channel();
    let answer = std::thread::Builder::new()
        .name(images::JOB_THREAD.into())
        .spawn(move || {
            let (to, from) = pipes.expect("piped");
            let _ = tx.send(talk(to, from, &svg, dir.as_deref(), most));
        })
        .and_then(|_| {
            let deadline = Instant::now() + time;
            while images::still_wanted() && Instant::now() < deadline {
                if let Ok(answer) = rx.recv_timeout(Duration::from_millis(50)) {
                    return answer;
                }
            }
            Err(ErrorKind::TimedOut.into())
        });
    kill_group(&mut child);
    // One that had already ended keeps its own code.
    let code = child.wait().ok().and_then(|status| status.code());
    let png = answer.ok().and_then(|data| Png::new(data).ok());
    let png = png.filter(|png| png.pixels() <= images::MAX_PIXELS as u64);
    png.ok_or_else(|| match code {
        Some(OUT_OF_MEMORY) => Failure::Memory,
        Some(FAILED) => Failure::Other("cannot be drawn".into()),
        _ => Failure::GivenUp,
    })
}

/// The most bytes a process with `memory` answers with. With [`MORE_MEMORY`]
/// it is enough for [`images::MAX_PIXELS`] that do not compress.
fn largest_answer(memory: u64) -> u64 {
    memory / 8
}

/// Send the SVG, and any files asked for when there is a `dir`, until the
/// picture comes, in at most `most` bytes.
fn talk(
    mut to: impl Write,
    mut from: impl Read,
    svg: &[u8],
    dir: Option<&Path>,
    most: u64,
) -> io::Result<Vec<u8>> {
    let mut hello = [0; HELLO.len()];
    from.read_exact(&mut hello)?;
    if hello != HELLO {
        return Err(ErrorKind::InvalidData.into());
    }
    send(&mut to, if dir.is_some() { LOCAL } else { WEB }, svg)?;
    let mut left = MAX_FILES;
    loop {
        match (receive(&mut from, most)?, dir) {
            ((PNG, png), _) => return Ok(png),
            ((FILE, href), Some(dir)) => {
                let href = String::from_utf8_lossy(&href);
                match read(dir, Path::new(&*href), left.min(MAX_FILE))? {
                    Some(data) => {
                        left -= data.len() as u64;
                        send(&mut to, FOUND, &data)?;
                    }
                    None => send(&mut to, NOT_FOUND, &[])?,
                }
            }
            _ => return Err(ErrorKind::InvalidData.into()),
        }
    }
}

/// The file `href` names from `dir`, if [`open`] opens it and it is one an
/// SVG may draw: an SVG by its name, or a PNG, JPEG, GIF or WebP by its bytes.
/// Fails if it has more than `most` bytes.
fn read(dir: &Path, href: &Path, most: u64) -> io::Result<Option<Vec<u8>>> {
    use imagesize::ImageType::{Gif, Jpeg, Png, Webp};
    let mut data = Vec::new();
    let read = open(dir, href).map(|file| file.take(most + 1).read_to_end(&mut data));
    if data.len() as u64 > most {
        return Err(ErrorKind::FileTooLarge.into());
    }
    let drawn = is_svg(href) || matches!(imagesize::image_type(&data), Ok(Gif | Jpeg | Png | Webp));
    Ok((drawn && matches!(read, Some(Ok(_)))).then_some(data))
}

/// The file `href` names from `dir`, if its name has an extension and it is
/// not a folder, a device or a FIFO.
fn open(dir: &Path, href: &Path) -> Option<File> {
    href.extension()?.to_str()?;
    // Not waiting for the other end of a FIFO, nor taking over a terminal.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(dir.join(href))
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

/// Whether `path` is named as an SVG.
pub fn is_svg(path: &Path) -> bool {
    let named = |ext| {
        path.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
    };
    named("svg") || named("svgz")
}

/// Whether smd was started to draw an SVG.
pub fn asked() -> bool {
    std::env::args_os().next().is_some_and(|name| name == NAME)
}

/// Draw the SVG that comes on stdin.
pub fn serve() -> ! {
    // SAFETY: alarm takes a number and has no memory effects.
    unsafe { libc::alarm(ALARM) };
    end_quietly();
    close_inherited("/dev/fd");
    // Before the limits, which leave no more files to open.
    images::svg_fonts();
    let number = |at| std::env::args().nth(at)?.parse().ok();
    let (Some(memory), Some(shrink)) = (number(1), number(2)) else {
        end(FAILED);
    };
    if !limit(CPU, memory) {
        end(FAILED);
    }
    let (tx, rx) = channel();
    let drawing = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            let mut out = io::stdout();
            let Ok((mode, svg)) = rx.recv() else {
                end(FAILED);
            };
            let asked = Mutex::new((io::stdout(), rx, HashMap::new()));
            // A file named more than once is asked for once.
            let files = |href: &str| {
                let (out, frames, known) = &mut *asked.lock().ok()?;
                if let Some(file) = known.get(href) {
                    return Option::clone(file);
                }
                send(out, FILE, href.as_bytes()).ok()?;
                let (tag, data) = frames.recv().ok()?;
                let file = (tag == FOUND).then(|| Arc::new(data));
                known.insert(href.to_string(), file.clone());
                file
            };
            let files: Option<&images::Files> = if mode == LOCAL { Some(&files) } else { None };
            let Ok(png) = images::draw_svg(&svg, files, shrink as f32) else {
                end(FAILED);
            };
            if png.len() as u64 > largest_answer(memory) {
                end(OUT_OF_MEMORY);
            }
            let sent = send(&mut out, PNG, &png);
            end(if sent.is_ok() { 0 } else { FAILED });
        });
    if drawing.is_err() || io::stdout().write_all(HELLO).is_err() {
        end(FAILED);
    }
    // Read to its end, which comes when smd ends.
    let mut input = io::stdin().lock();
    while let Ok(frame) = receive(&mut input, u64::MAX) {
        let _ = tx.send(frame);
    }
    end(FAILED)
}

/// End the process at once: nothing is allocated, dropped or flushed.
fn end(code: i32) -> ! {
    // SAFETY: _exit does not return and touches no memory.
    unsafe { libc::_exit(code) }
}

/// Have a crash end the process with a code, not a core dump or a crash
/// report.
fn end_quietly() {
    extern "C" fn crashed(_: libc::c_int) {
        end(CRASHED);
    }
    std::panic::set_hook(Box::new(|_| end(CRASHED)));
    // SAFETY: the handler only calls _exit, which a signal handler may. It
    // runs on the stack std gives each thread for its own, as the thread's
    // may be full.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = crashed as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_ONSTACK;
        for signal in [libc::SIGSEGV, libc::SIGBUS, libc::SIGABRT] {
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

/// Close every file but stdin, stdout and stderr. smd marks its own to be
/// closed, but on macOS another thread can start a process before it has.
/// Those open are listed in the folder `list`, if the system cannot close
/// them all by itself.
fn close_inherited(list: &str) {
    // SAFETY: nothing in this process has a file open yet.
    #[cfg(target_os = "linux")]
    if unsafe { libc::syscall(libc::SYS_close_range, 3, libc::c_uint::MAX, 0) } == 0 {
        return;
    }
    let number =
        |entry: io::Result<std::fs::DirEntry>| entry.ok()?.file_name().to_str()?.parse().ok();
    // All of them first, as one is that of the folder being read.
    let open: Vec<libc::c_int> = std::fs::read_dir(list)
        .map(|open| open.filter_map(number).collect())
        .unwrap_or_default();
    for fd in open.into_iter().filter(|&fd| fd > libc::STDERR_FILENO) {
        // SAFETY: as above.
        unsafe { libc::close(fd) };
    }
}

/// Limit this process to `cpu` seconds of processor time and `memory`
/// bytes, and let it open or write no files. False if that fails.
fn limit(cpu: u64, memory: u64) -> bool {
    let limit = |what, most: u64| {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: both calls are given a valid rlimit.
        unsafe {
            if libc::getrlimit(what, &mut limit) != 0 {
                return false;
            }
            limit.rlim_max = limit.rlim_max.min(most);
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(what, &limit) == 0
        }
    };
    MOST.store(memory as isize, Ordering::Relaxed);
    // For memory that is not allocated through [`Memory`], with room for
    // stacks. macOS has no such limit.
    let mapped = !cfg!(target_os = "linux") || limit(libc::RLIMIT_AS, memory + (1 << 30));
    mapped
        && limit(libc::RLIMIT_CPU, cpu)
        && limit(libc::RLIMIT_CORE, 0)
        && limit(libc::RLIMIT_FSIZE, 0)
        && limit(libc::RLIMIT_NOFILE, 0)
}

/// The system's allocator, which in a process that draws an SVG counts what
/// is allocated and ends the process past its limit.
pub struct Memory;

/// The most bytes that may be allocated at once, or 0 to count none.
static MOST: AtomicIsize = AtomicIsize::new(0);
static USED: AtomicIsize = AtomicIsize::new(0);

/// Count `size` more bytes, or fewer when it is negative.
fn count(size: isize) {
    let most = MOST.load(Ordering::Relaxed);
    if most != 0 && USED.fetch_add(size, Ordering::Relaxed).saturating_add(size) > most {
        end(OUT_OF_MEMORY);
    }
}

// SAFETY: every call is passed on to the system's allocator as it came. No
// layout is larger than isize::MAX, so the casts keep its size.
unsafe impl GlobalAlloc for Memory {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size() as isize);
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // Both are there while the bytes are copied.
        count(size as isize);
        let at = unsafe { System.realloc(at, layout, size) };
        count(-(layout.size() as isize));
        at
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        unsafe { System.dealloc(at, layout) };
        count(-(layout.size() as isize));
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::images::tests::png;
    use crate::testdir::TempDir;
    use std::time::Instant;

    /// Longer than anything here takes on a busy machine.
    const LONG: Duration = Duration::from_secs(30);

    /// What [`draw`] gives in this test program: `svg` drawn in process, or
    /// given up on if it ends with [`LIMIT`].
    pub fn draw_here(svg: &[u8], dir: Option<&Path>) -> Option<Result<Png, String>> {
        if svg.ends_with(LIMIT) {
            return Some(Err(GIVEN_UP.into()));
        }
        let read = dir.map(|dir| {
            |href: &str| {
                let file = read(dir, Path::new(href), MAX_FILE).ok()?;
                file.map(Arc::new)
            }
        });
        let files = read.as_ref().map(|read| read as &images::Files);
        Some(images::draw_svg(svg, files, 1.0).and_then(Png::new))
    }

    /// The end of an SVG that stands for one that hits a limit.
    pub const LIMIT: &[u8] = b"<!-- limit -->";

    /// What `script` answers, run by sh in place of smd.
    fn stand_in(script: &str, dir: Option<PathBuf>, time: Duration) -> Result<Png, Failure> {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let svg = b"<svg/>".as_slice().into();
        run(command, MORE_MEMORY, svg, dir, time)
    }

    /// A script that prints `bytes`.
    fn print(bytes: &[u8]) -> String {
        let octal: String = bytes.iter().map(|b| format!("\\{b:03o}")).collect();
        format!("printf '{octal}'")
    }

    /// Ends a script that has answered, so that it still takes the SVG.
    const WAIT: &str = "; read line";

    fn frame(tag: u8, bytes: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        send(&mut frame, tag, bytes).unwrap();
        frame
    }

    #[test]
    fn a_frame_is_read_only_whole_and_within_its_limit() {
        let whole = frame(PNG, b"abc");
        assert_eq!(receive(&mut &whole[..], 3).unwrap(), (PNG, b"abc".to_vec()));
        assert!(receive(&mut &whole[..], 2).is_err());
        assert!(receive(&mut &whole[..11], 3).is_err());
        assert!(receive(&mut &whole[..5], 3).is_err());
    }

    #[test]
    fn a_picture_is_taken_only_whole_and_in_frames_this_version_knows() {
        let answer = |hello: &[u8], frames: &[u8], then: &str| {
            let script = print(&[hello, frames].concat()) + then;
            stand_in(&script, None, LONG)
        };
        let good = frame(PNG, &png(4, 3));
        let whole = |frames: &[u8]| answer(HELLO, frames, WAIT);
        assert_eq!(whole(&good), Ok(Png::new(png(4, 3)).unwrap()));
        // The most pixels an SVG is drawn with, and more.
        assert!(whole(&frame(PNG, &png(8000, 5000))).is_ok());
        assert!(whole(&frame(PNG, &png(8000, 5001))).is_err());

        let answer = |hello, frames: &[u8]| answer(hello, frames, "");
        assert!(answer(b"smd-svg 0\n", &good).is_err());
        assert!(answer(b"", b"any other text, longer than a frame").is_err());
        assert!(answer(HELLO, &frame(PNG, b"not a PNG")).is_err());
        assert!(answer(HELLO, &frame(b'x', &png(4, 3))).is_err());
        assert!(answer(HELLO, &good[..good.len() - 1]).is_err());
        // Refused for its length, before any of it is read.
        let claim = [&[PNG][..], &(largest_answer(MORE_MEMORY) + 1).to_le_bytes()].concat();
        assert_eq!(answer(HELLO, &claim), Err(Failure::GivenUp));
    }

    #[test]
    fn a_process_that_crashes_or_does_not_start_gives_no_picture() {
        for crash in ["kill -SEGV $$", "kill -XCPU $$", "exit 5"] {
            assert_eq!(stand_in(crash, None, LONG), Err(Failure::GivenUp));
        }
        // These may go better another time.
        let failed = stand_in("exit 4", None, LONG);
        assert!(matches!(failed, Err(Failure::Other(_))), "{failed:?}");
        let gone = Command::new("/no/such/program");
        let failed = run(gone, MEMORY, [].into(), None, LONG);
        assert!(matches!(failed, Err(Failure::Other(_))), "{failed:?}");
    }

    #[test]
    fn a_process_that_takes_too_long_is_ended_with_what_it_started() {
        let dir = TempDir::new("svg-time");
        let script = format!(
            "(sleep 2; echo late > '{}') & wait",
            dir.join("late").display()
        );
        let started = Instant::now();
        let answer = stand_in(&script, None, Duration::from_millis(100));
        assert_eq!(answer, Err(Failure::GivenUp));
        assert!(started.elapsed() < Duration::from_secs(2));
        std::thread::sleep(Duration::from_secs(2));
        assert!(!dir.join("late").exists());
    }

    /// What [`draw_with`] gives when sh runs one of `scripts` for each try,
    /// and how many it ran.
    fn tries(scripts: [&str; 3]) -> (Result<Png, Failure>, usize) {
        tries_for(LONG, scripts)
    }

    /// [`tries`] that may take `time` each.
    fn tries_for(time: Duration, scripts: [&str; 3]) -> (Result<Png, Failure>, usize) {
        let ran = std::cell::Cell::new(0);
        let command = |memory, shrink| {
            let script = scripts[ran.replace(ran.get() + 1)];
            let expected = [(MEMORY, 1), (MORE_MEMORY, 1), (MORE_MEMORY, 2)][ran.get() - 1];
            assert_eq!((memory, shrink), expected);
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            Ok(command)
        };
        let answer = draw_with(command, Vec::new(), None, time);
        (answer, ran.get())
    }

    fn picture() -> String {
        print(&[HELLO, &frame(PNG, &png(4, 3))].concat()) + WAIT
    }

    #[test]
    fn only_a_process_out_of_memory_is_tried_again() {
        let picture = &picture();
        let (first, ran) = tries([picture, "exit 1", "exit 1"]);
        assert!(first.is_ok() && ran == 1);
        // Its code is seen every time, though smd also kills what it started.
        for _ in 0..50 {
            let (second, ran) = tries(["exit 3", picture, "exit 1"]);
            assert!(second.is_ok() && ran == 2, "{second:?} {ran}");
        }
        let (third, ran) = tries(["exit 3", "exit 3", picture]);
        assert!(third.is_ok() && ran == 3, "{third:?} {ran}");
        assert_eq!(tries(["exit 3"; 3]), (Err(Failure::Memory), 3));
        for other in ["exit 1", "exit 4", "kill -XCPU $$", "echo rubbish"] {
            let (answer, ran) = tries([other, picture, picture]);
            assert!(answer.is_err() && ran == 1, "{other}: {ran}");
            let (answer, ran) = tries(["exit 3", other, picture]);
            assert!(answer.is_err() && ran == 2, "{other}: {ran}");
        }
        let slow = tries_for(Duration::from_millis(100), ["sleep 9", picture, picture]);
        assert_eq!(slow, (Err(Failure::GivenUp), 1));
    }

    #[test]
    fn an_svg_no_longer_wanted_gives_way_to_others() {
        let dir = TempDir::new("svg-left");
        let key = |name: String| images::Key(format!("test:{name}"));
        let job = |script: String| -> images::Job {
            Box::new(move || {
                let command = move |_, _| {
                    let mut command = Command::new("/bin/sh");
                    command.args(["-c", &script]);
                    Ok(command)
                };
                draw_with(command, Vec::new(), None, LONG).map_err(|e| format!("{e:?}"))
            })
        };
        let mut store = images::Images::new((8, 16));
        // More than there are places, some of which wait as large ones.
        let slow = (0..12).map(|i| {
            let started = dir.join(format!("{i}")).display().to_string();
            let script = format!("echo >> '{started}'; [ {i} -lt 3 ] && exit 3; sleep 60");
            (key(format!("slow {i}")), job(script))
        });
        store.want(slow.collect());
        let count = || std::fs::read_dir(&*dir).unwrap().count();
        let begun = Instant::now();
        while count() < 4 {
            assert!(begun.elapsed() < LONG);
            std::thread::sleep(Duration::from_millis(5));
        }
        let left = Instant::now();
        let small = key("small".into());
        store.want(vec![(small.clone(), job(picture()))]);
        while store.ready(&small).is_none() {
            assert_eq!(store.error(&small), None);
            assert!(left.elapsed() < Duration::from_secs(5));
            store.receive();
            std::thread::sleep(Duration::from_millis(5));
        }
        // Those that waited never start.
        let started = count();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(count(), started);
        assert!(started < 12);
    }

    #[test]
    fn the_processor_limit_is_the_first_a_busy_svg_reaches() {
        // Even with a quarter of a core.
        assert!(TIME.as_secs() >= 4 * CPU);
        assert!(u64::from(ALARM) > TIME.as_secs());
    }

    #[test]
    fn large_svgs_wait_for_each_other_and_small_ones_do_not() {
        let dir = TempDir::new("svg-large");
        let path = |name: &str| dir.join(name).display().to_string();
        // Fails if another runs, and ends when the test says so.
        let large = format!(
            "mkdir '{0}' || exit 1; until [ -e '{1}' ]; do sleep 0.01; done; rmdir '{0}'; {2}",
            path("running"),
            path("go"),
            picture()
        );
        std::thread::scope(|scope| {
            let all: Vec<_> = (0..6)
                .map(|_| scope.spawn(|| tries(["exit 3", &large, "exit 1"]).0.is_ok()))
                .collect();
            let started = Instant::now();
            while !dir.join("running").exists() {
                assert!(started.elapsed() < LONG);
                std::thread::sleep(Duration::from_millis(5));
            }
            // More than there are places.
            for _ in 0..8 {
                assert!(tries([&picture(), "exit 1", "exit 1"]).0.is_ok());
            }
            assert!(dir.join("running").exists() && !all.iter().any(|t| t.is_finished()));
            std::fs::write(dir.join("go"), "").unwrap();
            for large in all {
                assert!(large.join().unwrap());
            }
        });
    }

    #[test]
    fn a_process_starts_with_no_environment_and_no_terminal() {
        // Set by cargo; a shell may set the usual ones itself.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        for check in [
            "[ -z \"$CARGO_MANIFEST_DIR\" ]",
            "[ \"$PWD\" = / ]",
            "! (: < /dev/tty) 2> /dev/null",
        ] {
            let script = format!("{check} && {}", picture());
            assert!(stand_in(&script, None, LONG).is_ok(), "{check}");
        }
    }

    #[test]
    fn only_a_local_svg_is_given_the_files_it_asks_for() {
        let dir = TempDir::new("svg-files");
        std::fs::write(dir.join("a.png"), png(1, 1)).unwrap();
        // Asks for a file, then gives the picture if it is sent one: past the
        // SVG's frame of 15 bytes comes the file's tag.
        let script = format!(
            "{}; [ \"$(head -c 16 | tail -c 1)\" = f ] && {}{WAIT}",
            print(&[HELLO, &frame(FILE, b"a.png")].concat()),
            print(&frame(PNG, &png(4, 3)))
        );
        assert!(stand_in(&script, Some(dir.to_path_buf()), LONG).is_ok());
        assert!(stand_in(&script, None, LONG).is_err());
    }

    #[test]
    fn a_file_too_large_to_read_fails_the_picture() {
        let dir = TempDir::new("svg-too-large");
        let file = File::create(dir.join("a.svg")).unwrap();
        file.set_len(MAX_FILE).unwrap();
        let ask = [HELLO, &frame(FILE, b"a.svg"), &frame(PNG, &png(4, 3))].concat();
        // As it goes on without looking at what it is sent.
        let script = format!("{}; cat > /dev/null", print(&ask));
        let draw = || stand_in(&script, Some(dir.to_path_buf()), LONG);
        assert!(draw().is_ok());
        file.set_len(MAX_FILE + 1).unwrap();
        assert_eq!(draw(), Err(Failure::GivenUp));
        // As do too many together.
        file.set_len(MAX_FILE).unwrap();
        let files = usize::try_from(MAX_FILES / MAX_FILE).unwrap();
        let asks = |n| {
            let frames = [frame(FILE, b"a.svg").repeat(n), frame(PNG, &png(4, 3))].concat();
            let frames = [HELLO, &frames].concat();
            talk(io::sink(), &frames[..], b"", Some(&dir), 1000)
        };
        assert!(asks(files).is_ok());
        assert!(asks(files + 1).is_err());
    }

    #[test]
    fn a_file_is_read_only_if_an_svg_may_draw_it() {
        let dir = TempDir::new("svg-read");
        let read = |name: &str| read(&dir, Path::new(name), 24).unwrap();
        let picture = png(1, 1)[..24].to_vec();
        for name in ["a.png", "a.txt", "no-extension"] {
            std::fs::write(dir.join(name), &picture).unwrap();
        }
        // Told by its bytes, but its name must have an extension.
        assert_eq!(read("a.png"), Some(picture.clone()));
        assert_eq!(read("a.txt"), Some(picture));
        assert_eq!(read("no-extension"), None);
        std::fs::write(dir.join("notes.txt"), "private").unwrap();
        assert_eq!(read("notes.txt"), None);
        // An SVG is told by its name.
        std::fs::write(dir.join("a.SVGZ"), "any").unwrap();
        assert_eq!(read("a.SVGZ"), Some(b"any".to_vec()));
        assert_eq!(read("none.svg"), None);
        std::fs::create_dir(dir.join("folder.svg")).unwrap();
        assert_eq!(read("folder.svg"), None);
        std::os::unix::fs::symlink("/dev/zero", dir.join("device.svg")).unwrap();
        assert_eq!(read("device.svg"), None);
        let fifo = std::ffi::CString::new(dir.join("fifo.svg").to_str().unwrap()).unwrap();
        // SAFETY: fifo is a valid path for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // No one writes to it, and this does not wait for that.
        assert_eq!(read("fifo.svg"), None);
    }

    /// The limit [`limited`] is to run into, when this test program was
    /// started for that.
    const CASE: &str = "SMD_TEST_LIMIT";

    /// Not a test of its own: [`a_process_ends_at_its_limits`] runs it in a
    /// process of its own, which does not survive it.
    #[test]
    fn limited() {
        let Ok(case) = std::env::var(CASE) else {
            return;
        };
        fn deep(n: u64) -> u64 {
            std::hint::black_box([n; 64])[0] + if n == 0 { 0 } else { deep(n + 1) }
        }
        if case == "plain" {
            std::hint::black_box(deep(1));
        }
        end_quietly();
        if case == "descriptors" {
            // SAFETY: open is given a valid path, and fcntl only looks.
            let open = unsafe {
                let fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                close_inherited(if cfg!(target_os = "linux") {
                    "/none"
                } else {
                    "/dev/fd"
                });
                libc::fcntl(fd, libc::F_GETFD) != -1
            };
            end(if open { 8 } else { 7 });
        }
        const MOST: usize = 64 << 20;
        assert!(limit(1, MOST as u64));
        match case.as_str() {
            "memory" => {
                let held: Vec<Vec<u8>> = (0..(2 * MOST) >> 20).map(|_| vec![0; 1 << 20]).collect();
                std::hint::black_box(held);
            }
            "within" => {
                // What is given back does not count.
                for _ in 0..8 {
                    std::hint::black_box(vec![0u8; MOST / 2]);
                }
                let mut grown = std::hint::black_box(vec![0u8; 1 << 20]);
                grown.reserve_exact(MOST / 2);
                std::hint::black_box(grown);
                end(7);
            }
            "processor" => loop {
                std::hint::spin_loop();
            },
            "stack" => {
                std::hint::black_box(deep(1));
            }
            "panic" => panic!("on purpose"),
            "files" => {
                if File::open("/dev/null").is_err() {
                    end(7);
                }
            }
            _ => unreachable!("{case}"),
        }
        end(8);
    }

    #[test]
    fn a_process_ends_at_its_limits() {
        use std::os::unix::process::ExitStatusExt;
        let run = |case: &str| {
            let started = Instant::now();
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "svg::tests::limited", "--nocapture"])
                .env(CASE, case)
                .output()
                .unwrap();
            // A crash report would take longer, and print something.
            assert!(started.elapsed() < LONG, "{case}: {:?}", started.elapsed());
            assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{case}");
            out.status
        };
        assert_eq!(run("memory").code(), Some(OUT_OF_MEMORY));
        assert_eq!(run("within").code(), Some(7));
        assert_eq!(run("files").code(), Some(7));
        assert_eq!(run("descriptors").code(), Some(7));
        assert_eq!(run("stack").code(), Some(CRASHED));
        assert_eq!(run("panic").code(), Some(CRASHED));
        let signal = run("processor").signal();
        assert!(
            matches!(signal, Some(libc::SIGXCPU | libc::SIGKILL)),
            "{signal:?}"
        );
    }

    /// Temporary: what a stack overflow leaves behind on macOS.
    #[cfg(target_os = "macos")]
    #[test]
    fn look_at_a_stack_overflow() {
        use std::fmt::Write as _;
        let mut said = String::from("\nLOOK start\n");
        let list = |said: &mut String, when: &str| {
            let home = std::env::var("HOME").unwrap();
            for dir in [
                format!("{home}/Library/Logs/DiagnosticReports"),
                "/Library/Logs/DiagnosticReports".into(),
            ] {
                let names: Vec<_> = std::fs::read_dir(&dir)
                    .map(|d| {
                        d.flatten()
                            .map(|e| e.file_name().into_string().unwrap())
                            .collect()
                    })
                    .unwrap_or_else(|e| vec![e.to_string()]);
                let _ = writeln!(
                    said,
                    "LOOK {when}: {dir}: {} files, smd: {:?}",
                    names.len(),
                    names
                        .iter()
                        .filter(|n| n.contains("smd"))
                        .collect::<Vec<_>>()
                );
            }
        };
        list(&mut said, "before");
        for case in ["stack", "panic", "stack", "plain", "plain"] {
            let started = Instant::now();
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "svg::tests::limited", "--nocapture"])
                .env(CASE, case)
                .output()
                .unwrap();
            let _ = writeln!(
                said,
                "LOOK {case}: {:?} in {:?}, stderr {:?}",
                out.status,
                started.elapsed(),
                String::from_utf8_lossy(&out.stderr)
            );
            std::thread::sleep(Duration::from_secs(8));
            list(&mut said, case);
        }
        io::stderr().write_all(said.as_bytes()).unwrap();
    }
}
