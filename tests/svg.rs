//! SVGs are drawn by a second smd process, which these tests start by hand
//! or through a whole smd on a terminal.
#![cfg(unix)]

use std::fs::File;
use std::io::{Cursor, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod pty;
use pty::pty;

const SMD: &str = env!("CARGO_BIN_EXE_smd");

/// Longer than anything here takes on a busy machine.
const LONG: Duration = Duration::from_secs(30);

fn svg(width: u32, height: u32, body: &str) -> String {
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' xmlns:xlink='http://www.w3.org/1999/xlink' \
         width='{width}' height='{height}'>{body}</svg>"
    )
}

const RED: &str = "<rect width='5' height='3' fill='red'/>";

/// The process that draws an SVG, started as smd starts it.
fn drawer() -> Child {
    drawer_with(256 << 20, 1)
}

/// [`drawer`] with `memory` bytes to use, its sides divided by `shrink`.
fn drawer_with(memory: u64, shrink: u8) -> Child {
    Command::new(SMD)
        .arg0("smd-svg")
        .args([memory.to_string(), shrink.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .spawn()
        .unwrap()
}

fn send(child: &mut Child, tag: u8, bytes: &[u8]) {
    let to = child.stdin.as_mut().unwrap();
    to.write_all(&[tag]).unwrap();
    to.write_all(&(bytes.len() as u64).to_le_bytes()).unwrap();
    to.write_all(bytes).unwrap();
}

fn receive(child: &mut Child) -> (u8, Vec<u8>) {
    let from = child.stdout.as_mut().unwrap();
    let mut head = [0; 9];
    from.read_exact(&mut head).unwrap();
    let len = u64::from_le_bytes(head[1..].try_into().unwrap());
    let mut bytes = vec![0; len as usize];
    from.read_exact(&mut bytes).unwrap();
    (head[0], bytes)
}

/// The start of the answer, which tells versions of smd whose arguments,
/// frames and codes differ apart. It does not change with every release, as
/// on macOS an smd still open after an upgrade starts the new one.
const HELLO: &[u8] = b"smd-svg 1\n";

fn hello(child: &mut Child) {
    let mut line = [0; HELLO.len()];
    let from = child.stdout.as_mut().unwrap();
    from.read_exact(&mut line).unwrap();
    assert_eq!(line, HELLO);
}

/// Wait for `child` to end, and give its exit code.
fn ended(child: &mut Child) -> Option<i32> {
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code();
        }
        if started.elapsed() > LONG {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still running");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The size and pixels of an RGBA PNG.
fn pixels(png: &[u8]) -> ((u32, u32), Vec<[u8; 4]>) {
    let mut reader = png::Decoder::new(Cursor::new(png)).read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut data).unwrap();
    ((info.width, info.height), data.as_chunks::<4>().0.to_vec())
}

#[test]
fn an_svg_is_drawn() {
    let mut child = drawer();
    hello(&mut child);
    let body = "<rect width='1' height='2' fill='#0b6e6e'/><rect x='1' width='1' height='1'/>";
    send(&mut child, b'w', svg(2, 2, body).as_bytes());
    let (tag, png) = receive(&mut child);
    assert_eq!(tag, b'p');
    let (teal, black, clear) = ([0x0b, 0x6e, 0x6e, 255], [0, 0, 0, 255], [0; 4]);
    let top = [teal, teal, black, black];
    let bottom = [teal, teal, clear, clear];
    let picture = [top, top, bottom, bottom].concat();
    assert_eq!(pixels(&png), ((4, 4), picture));
    assert_eq!(ended(&mut child), Some(0));
}

#[test]
fn one_that_needs_more_memory_ends_with_a_code_of_its_own() {
    // 4 megapixels, so 16 MB before it is a PNG.
    let large = svg(1000, 1000, "");
    let mut child = drawer_with(16 << 20, 1);
    hello(&mut child);
    send(&mut child, b'w', large.as_bytes());
    assert_eq!(ended(&mut child), Some(3));
    let mut child = drawer();
    hello(&mut child);
    send(&mut child, b'w', large.as_bytes());
    assert_eq!(receive(&mut child).0, b'p');
}

#[test]
fn an_svg_can_be_drawn_with_a_quarter_of_the_pixels() {
    let mut child = drawer_with(256 << 20, 2);
    hello(&mut child);
    let red = "<rect width='6' height='4' fill='red'/>";
    send(&mut child, b'w', svg(6, 4, red).as_bytes());
    let red = vec![[255, 0, 0, 255]; 6 * 4];
    assert_eq!(pixels(&receive(&mut child).1), ((6, 4), red));
}

#[test]
fn a_file_named_more_than_once_is_asked_for_once() {
    let red = include_bytes!("fixtures/red-5x3.jpg");
    let image = |name, x| format!("<image xlink:href='{name}' x='{x}' width='5' height='3'/>");
    let body = image("a.jpg", 0) + &image("no.jpg", 0) + &image("a.jpg", 5) + &image("no.jpg", 5);
    let mut child = drawer();
    hello(&mut child);
    send(&mut child, b'l', svg(10, 3, &body).as_bytes());
    assert_eq!(receive(&mut child), (b'?', b"a.jpg".to_vec()));
    send(&mut child, b'f', red);
    assert_eq!(receive(&mut child), (b'?', b"no.jpg".to_vec()));
    send(&mut child, b'n', b"");
    let (tag, png) = receive(&mut child);
    assert_eq!(tag, b'p');
    // Both are drawn.
    assert!(pixels(&png).1.iter().all(|p| p[3] == 255));
}

#[test]
fn only_a_local_svg_asks_for_files() {
    let red = include_bytes!("fixtures/red-5x3.jpg");
    let body = "<image xlink:href='red.jpg' width='5' height='3'/>";
    let mut child = drawer();
    hello(&mut child);
    send(&mut child, b'l', svg(5, 3, body).as_bytes());
    assert_eq!(receive(&mut child), (b'?', b"red.jpg".to_vec()));
    send(&mut child, b'f', red);
    let (tag, png) = receive(&mut child);
    assert_eq!(tag, b'p');
    let [r, g, b, a] = pixels(&png).1[0];
    assert!(r > 150 && g < 80 && b < 80 && a == 255, "{r} {g} {b} {a}");
    assert_eq!(ended(&mut child), Some(0));

    let mut child = drawer();
    hello(&mut child);
    send(&mut child, b'w', svg(5, 3, body).as_bytes());
    let (tag, png) = receive(&mut child);
    assert_eq!(tag, b'p');
    assert!(pixels(&png).1.iter().all(|p| p[3] == 0));
}

#[test]
fn it_ends_when_its_input_is_rubbish_or_ends() {
    let mut rubbish = drawer();
    send(&mut rubbish, b'w', b"not an SVG");
    assert_eq!(ended(&mut rubbish), Some(4));

    // smd was killed before it sent anything.
    let mut closed = drawer();
    hello(&mut closed);
    drop(closed.stdin.take());
    assert_eq!(ended(&mut closed), Some(4));

    // And while the SVG waits for a file.
    let mut waiting = drawer();
    hello(&mut waiting);
    let body = "<image xlink:href='red.jpg' width='5' height='3'/>";
    send(&mut waiting, b'l', svg(5, 3, body).as_bytes());
    receive(&mut waiting);
    drop(waiting.stdin.take());
    assert_eq!(ended(&mut waiting), Some(4));
}

#[test]
fn it_holds_no_file_it_was_not_given() {
    let mut ends = [0; 2];
    // SAFETY: pipe fills in both ends, which are then owned here alone.
    let (mut read, write) = unsafe {
        assert_eq!(libc::pipe(ends.as_mut_ptr()), 0);
        (File::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1]))
    };
    let mut child = drawer();
    drop(write);
    hello(&mut child);
    // The end of the pipe is seen while the process still waits for input.
    let mut pfd = libc::pollfd {
        fd: read.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    let ready = unsafe { libc::poll(&mut pfd, 1, LONG.as_millis() as i32) };
    assert_eq!(ready, 1);
    assert_eq!(read.read(&mut [0]).unwrap(), 0);
    assert!(child.try_wait().unwrap().is_none());
    drop(child.stdin.take());
    ended(&mut child);
}

/// smd on a terminal that draws images.
struct Screen {
    smd: Child,
    master: OwnedFd,
    /// All smd has written. It is read all the time, as on macOS a process
    /// does not end until the terminal has read what it wrote.
    seen: Arc<Mutex<Vec<u8>>>,
}

impl Screen {
    /// Start `smd` with `note` written to `dir`, with the descriptors in
    /// `closed` closed.
    fn new(smd: &Path, dir: &Path, note: &str, closed: &'static [i32]) -> Screen {
        std::fs::write(dir.join("note.md"), note).unwrap();
        let (master, slave) = pty();
        // By a relative path, as smd starts itself again from another folder.
        let mut command = Command::new(Path::new(".").join(smd.file_name().unwrap()));
        command
            .current_dir(smd.parent().unwrap())
            .arg(dir.join("note.md"))
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir)
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                libc::setsid();
                libc::ioctl(libc::STDOUT_FILENO, libc::TIOCSCTTY as _, 0);
                for &fd in closed {
                    libc::close(fd);
                }
                Ok(())
            });
        }
        let smd = command.spawn().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut terminal = File::from(master.try_clone().unwrap());
        let screen = Screen {
            smd,
            master,
            seen: seen.clone(),
        };
        std::thread::spawn(move || {
            let mut chunk = [0; 65536];
            while let Ok(n @ 1..) = terminal.read(&mut chunk) {
                seen.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        });
        screen
    }

    /// Wait until smd has written `text`.
    fn wait_for(&self, text: &str) {
        let started = Instant::now();
        while !self.shows(text) {
            assert!(started.elapsed() < LONG, "no {text:?} in {}", self.text());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn shows(&self, text: &str) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.windows(text.len()).any(|w| w == text.as_bytes())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap())
            .escape_debug()
            .to_string()
    }

    fn write(&self, text: &str) {
        let mut terminal = File::from(self.master.try_clone().unwrap());
        terminal.write_all(text.as_bytes()).unwrap();
    }

    /// Answer smd's questions as a terminal that draws images does.
    fn answer(&self) {
        self.wait_for("\x1b[c");
        self.write("\x1b[6;16;8t\x1b_Gi=31;OK\x1b\\\x1b[?62c");
    }

    /// The process group in the foreground of the terminal.
    fn foreground(&self) -> i32 {
        // SAFETY: tcgetpgrp only looks at the descriptor.
        unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }
    }

    /// The processes smd has started that still run.
    fn children(&self) -> Vec<u32> {
        let smd = self.smd.id();
        let processes = processes().into_iter();
        processes.filter(|p| p.1 == smd).map(|p| p.0).collect()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.smd.kill();
        let _ = self.smd.wait();
    }
}

/// Every process that runs, with its parent.
fn processes() -> Vec<(u32, u32)> {
    let ps = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat="])
        .output()
        .unwrap();
    let text = String::from_utf8(ps.stdout).unwrap();
    let process = |line: &str| {
        let mut parts = line.split_whitespace();
        let (pid, parent) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        (!parts.next()?.starts_with('Z')).then_some((pid, parent))
    };
    text.lines().filter_map(process).collect()
}

/// An empty folder named `name` for a test's files.
fn folder(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The start of a PNG 10 by 6 pixels, which [`RED`] is drawn as, as it is
/// sent to the terminal.
const DRAWN: &str = "iVBORw0KGgoAAAANSUhEUgAAAAoAAAAG";

#[test]
fn a_note_shows_the_svgs_that_draw_and_the_alt_text_of_the_rest() {
    let dir = folder("svg-note");
    std::fs::write(dir.join("red.svg"), svg(5, 3, RED)).unwrap();
    std::fs::write(dir.join("bad.svg"), "<svg").unwrap();
    let note = "![good](red.svg)\n\n![bad picture](bad.svg)\n\nThe end.\n";
    let mut screen = Screen::new(Path::new(SMD), &dir, note, &[]);
    screen.answer();
    screen.wait_for("end.");
    let foreground = screen.foreground();
    screen.wait_for(DRAWN);
    screen.wait_for("picture]");
    // Both processes are gone, waited for, and left the terminal alone.
    let started = Instant::now();
    while !screen.children().is_empty() {
        assert!(started.elapsed() < LONG);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(screen.foreground(), foreground);
    assert_eq!(foreground, screen.smd.id() as i32);
    for word in ["SVG", "panicked", "smd-svg", "rror"] {
        assert!(!screen.shows(word), "{word} in {}", screen.text());
    }
    screen.write("q");
    assert_eq!(ended(&mut screen.smd), Some(0));
}

#[test]
fn svgs_are_drawn_when_smd_starts_with_a_closed_descriptor() {
    // std opens /dev/null in place of a closed one before main runs, so the
    // pipes to the process never take its number.
    for (name, closed) in [("svg-no-stdin", &[0]), ("svg-no-stderr", &[2])] {
        let dir = folder(name);
        std::fs::write(dir.join("red.svg"), svg(5, 3, RED)).unwrap();
        let mut screen = Screen::new(Path::new(SMD), &dir, "![red](red.svg)\n", closed);
        screen.answer();
        screen.wait_for(DRAWN);
        screen.write("q");
        assert_eq!(ended(&mut screen.smd), Some(0), "{name}");
    }
}

/// An upgrade removes the running smd's file, or puts another in its place.
#[cfg(target_os = "linux")]
#[test]
fn svgs_are_drawn_after_smd_itself_is_replaced() {
    use std::os::unix::fs::PermissionsExt;
    for replaced in [false, true] {
        let dir = folder(if replaced {
            "svg-replaced"
        } else {
            "svg-removed"
        });
        std::fs::write(dir.join("red.svg"), svg(5, 3, RED)).unwrap();
        let smd = dir.join("smd-copy");
        std::fs::copy(SMD, &smd).unwrap();
        let mut screen = Screen::new(&smd, &dir, "![red](red.svg)\n", &[]);
        // It waits for the terminal's answers, and draws once it has them.
        screen.wait_for("\x1b[c");
        std::fs::remove_file(&smd).unwrap();
        if replaced {
            std::fs::write(&smd, "#!/bin/sh\n: > started\n").unwrap();
            std::fs::set_permissions(&smd, PermissionsExt::from_mode(0o755)).unwrap();
        }
        screen.answer();
        screen.wait_for(DRAWN);
        screen.write("q");
        assert_eq!(ended(&mut screen.smd), Some(0));
    }
}

/// smd showing a note of large SVGs, and the processes drawing them.
fn drawing(name: &str) -> (Screen, Vec<u32>) {
    let dir = folder(name);
    let mut note = String::from("# Large\n\n");
    for i in 0..12 {
        let file = format!("{i}.svg");
        std::fs::write(dir.join(&file), svg(2000 + i, 1000, "")).unwrap();
        note += &format!("![large]({file})\n\n");
    }
    let screen = Screen::new(Path::new(SMD), &dir, &note, &[]);
    screen.answer();
    let started = Instant::now();
    loop {
        let children = screen.children();
        if !children.is_empty() {
            assert!(children.len() <= 4, "{children:?}");
            return (screen, children);
        }
        assert!(started.elapsed() < LONG, "nothing drew");
    }
}

/// Check that every one of `children` ends soon.
fn all_end(children: &[u32]) {
    let started = Instant::now();
    while processes().iter().any(|p| children.contains(&p.0)) {
        assert!(started.elapsed() < Duration::from_secs(1), "{children:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn quitting_does_not_wait_for_svgs() {
    let (mut screen, children) = drawing("svg-quit");
    screen.wait_for("\x1b[?25l");
    screen.write("q");
    let quit = Instant::now();
    assert_eq!(ended(&mut screen.smd), Some(0));
    assert!(
        quit.elapsed() < Duration::from_secs(1),
        "{:?}",
        quit.elapsed()
    );
    all_end(&children);
}

#[test]
fn the_processes_end_when_smd_is_killed() {
    let (mut screen, children) = drawing("svg-killed");
    screen.smd.kill().unwrap();
    screen.smd.wait().unwrap();
    all_end(&children);
}
